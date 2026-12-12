package com.pass.credentialprovider

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.os.Bundle
import android.text.InputType
import android.view.WindowManager
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.credentials.CreatePasswordRequest
import androidx.credentials.CreatePasswordResponse
import androidx.credentials.GetCredentialResponse
import androidx.credentials.GetPasswordOption
import androidx.credentials.PasswordCredential
import androidx.credentials.provider.PendingIntentHandler
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID
import java.util.concurrent.Executors

/** 凭据结果仅在用户输入主密码并确认后交还系统请求。 */
class PassCredentialSettingsActivity : Activity() {
    private lateinit var root: LinearLayout
    private lateinit var master: EditText
    private lateinit var confirmation: EditText
    private lateinit var syncKey: EditText
    private lateinit var status: TextView
    private val executor = Executors.newSingleThreadExecutor()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(40, 40, 40, 40)
        }
        line("Pass 密码保险库", 22f)
        master = input("主密码", true)
        confirmation = input("首次设置时再次输入主密码", true)
        confirmation.visibility = if (AndroidVault.exists(this)) android.view.View.GONE else android.view.View.VISIBLE
        status = line("")
        val action = intent.getStringExtra(PassProviderRepository.EXTRA_ACTION).orEmpty()
        when (action) {
            PassProviderRepository.ACTION_GET -> showGet()
            PassProviderRepository.ACTION_CREATE -> showCreate()
            else -> {
                line(if (AndroidVault.exists(this)) "已配置加密保险库，可在系统凭据设置中启用 Pass。" else "导入 V2 同步包，或在保存密码请求中创建保险库。")
                syncKey = input("同步包加密密钥，明文包可留空", true)
                button("导入同步包") {
                    if (AndroidVault.exists(this)) {
                        AlertDialog.Builder(this).setMessage("将替换本机保险库，原密文会保留为一份加密备份。")
                            .setPositiveButton("选择文件") { _, _ -> chooseBundle() }
                            .setNegativeButton("取消", null).show()
                    } else chooseBundle()
                }
            }
        }
        setContentView(ScrollView(this).apply { addView(root) })
    }

    private fun line(text: String, size: Float = 16f): TextView =
        TextView(this).apply { this.text = text; textSize = size; setPadding(0, 0, 0, 20); root.addView(this) }

    private fun input(hint: String, secret: Boolean = false): EditText =
        EditText(this).apply {
            this.hint = hint
            isSingleLine = true
            if (secret) inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            root.addView(this)
        }

    private fun button(text: String, action: () -> Unit) {
        root.addView(Button(this).apply { this.text = text; setOnClickListener { action() } })
    }

    private fun password(): String {
        val value = master.text.toString()
        require(value.isNotEmpty()) { "请输入主密码" }
        if (!AndroidVault.exists(this)) require(value == confirmation.text.toString()) { "两次主密码不一致" }
        return value
    }

    private fun work(task: () -> Unit) {
        status.text = "正在处理…"
        for (index in 0 until root.childCount) if (root.getChildAt(index) is Button) root.getChildAt(index).isEnabled = false
        executor.execute {
            try { task() } catch (_: Exception) {
                runOnUiThread { status.text = "操作失败，请核对主密码、同步密钥和文件格式。" }
            } finally {
                runOnUiThread {
                    if (!isFinishing && !isDestroyed) {
                        for (index in 0 until root.childCount) if (root.getChildAt(index) is Button) root.getChildAt(index).isEnabled = true
                    }
                }
            }
        }
    }

    private fun showGet() {
        val request = PendingIntentHandler.retrieveProviderGetCredentialRequest(intent)
        if (request == null) { status.text = "系统密码请求无效，请重新选择账号。"; return }
        line("请求应用 " + request.callingAppInfo.packageName)
        line("所选用户名 " + intent.getStringExtra(PassProviderRepository.EXTRA_USERNAME).orEmpty())
        button("解锁并提供所选密码") {
            val password = runCatching { password() }.getOrElse { status.text = it.message; return@button }
            val id = intent.getStringExtra(PassProviderRepository.EXTRA_ACCOUNT_ID).orEmpty()
            work {
                val payload = AndroidVault.load(this, password)
                val accounts = payload.getJSONArray("accounts")
                val account = (0 until accounts.length()).map(accounts::getJSONObject).single {
                    it.optString("recordId").ifEmpty { it.optString("id") } == id &&
                        !it.optBoolean("isDeleted") && !it.optBoolean("isPermanentlyDeleted")
                }
                val username = account.getString("username")
                require(request.credentialOptions.filterIsInstance<GetPasswordOption>().any {
                    it.allowedUserIds.isEmpty() || username in it.allowedUserIds
                }) { "账号不属于本次密码请求" }
                val credential = PasswordCredential(username, account.getString("password"))
                val result = Intent()
                PendingIntentHandler.setGetCredentialResponse(result, GetCredentialResponse(credential), request)
                runOnUiThread {
                    master.text.clear()
                    setResult(RESULT_OK, result)
                    finish()
                }
            }
        }
    }

    private fun showCreate() {
        val request = PendingIntentHandler.retrieveProviderCreateCredentialRequest(intent)
        val credential = request?.callingRequest as? CreatePasswordRequest
        if (request == null || credential == null) { status.text = "只支持系统密码保存请求。"; return }
        line("请求应用 " + request.callingAppInfo.packageName)
        line("保存用户名 " + credential.id)
        val site = input("站点或应用标识").apply { setText(request.callingAppInfo.packageName) }
        button("解锁并保存密码") {
            val password = runCatching { password() }.getOrElse { status.text = it.message; return@button }
            val siteValue = site.text.toString().trim()
            if (siteValue.isEmpty()) { status.text = "请填写站点或应用标识"; return@button }
            work {
                val payload = if (AndroidVault.exists(this)) AndroidVault.load(this, password)
                    else JSONObject().put("accounts", JSONArray()).put("folders", JSONArray()).put("passkeys", JSONArray())
                val accounts = payload.getJSONArray("accounts")
                val now = System.currentTimeMillis()
                val account = JSONObject().put("recordId", UUID.randomUUID().toString())
                    .put("accountId", siteValue + "-" + now + "-" + credential.id)
                    .put("sites", JSONArray().put(siteValue)).put("canonicalSite", siteValue)
                    .put("username", credential.id).put("usernameAtCreate", credential.id)
                    .put("password", credential.password).put("note", "")
                    .put("createdAtMs", now).put("updatedAtMs", now)
                    .put("usernameUpdatedAtMs", now).put("passwordUpdatedAtMs", now)
                    .put("usernameUpdatedDeviceName", "Android").put("passwordUpdatedDeviceName", "Android")
                    .put("createdDeviceName", "Android").put("lastOperatedDeviceName", "Android")
                accounts.put(account)
                AndroidVault.save(this, payload, password)
                val result = Intent()
                PendingIntentHandler.setCreateCredentialResponse(result, CreatePasswordResponse())
                runOnUiThread {
                    master.text.clear()
                    setResult(RESULT_OK, result)
                    finish()
                }
            }
        }
    }

    private fun chooseBundle() {
        startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            type = "application/json"
            addCategory(Intent.CATEGORY_OPENABLE)
        }, 10)
    }

    @Deprecated("兼容当前最小系统文件选择流程")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        val uri = data?.data
        if (requestCode != 10 || resultCode != RESULT_OK || uri == null) return
        val password = runCatching { password() }.getOrElse { status.text = it.message; return }
        val key = syncKey.text.toString()
        work {
            if (AndroidVault.exists(this)) AndroidVault.load(this, password)
            val raw = contentResolver.openInputStream(uri)?.use { input ->
                val bytes = input.readNBytes(16 * 1024 * 1024 + 1)
                require(bytes.size <= 16 * 1024 * 1024)
                String(bytes, Charsets.UTF_8)
            } ?: error("文件不可读")
            AndroidVault.save(this, AndroidVaultCrypto.importSyncBundle(raw, key), password)
            runOnUiThread {
                master.text.clear()
                confirmation.text.clear()
                syncKey.text.clear()
                status.text = "已导入加密保险库，可在系统密码提供者中选择 Pass。"
            }
        }
    }

    override fun onDestroy() {
        executor.shutdownNow()
        super.onDestroy()
    }
}
