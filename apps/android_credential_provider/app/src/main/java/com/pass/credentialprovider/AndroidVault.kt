package com.pass.credentialprovider

import android.content.Context
import android.util.AtomicFile
import org.json.JSONObject
import java.io.File

/** AtomicFile 在中断后回滚旧密文，索引和密码在同一个版本中提交。 */
object AndroidVault {
    private const val FILE_NAME = "pass-vault-v1.json"

    private fun file(context: Context) = AtomicFile(File(context.filesDir, FILE_NAME))

    fun exists(context: Context) = file(context).baseFile.exists()

    @Synchronized fun load(context: Context, password: String): JSONObject =
        AndroidVaultCrypto.decrypt(String(file(context).readFully(), Charsets.UTF_8), password)

    fun index(context: Context): JSONObject =
        if (exists(context)) AndroidVaultCrypto.readIndex(String(file(context).readFully(), Charsets.UTF_8))
        else JSONObject().put("accounts", org.json.JSONArray())

    @Synchronized fun save(context: Context, payload: JSONObject, password: String) {
        val encoded = AndroidVaultCrypto.encrypt(payload, password).toByteArray(Charsets.UTF_8)
        val target = file(context)
        if (exists(context)) {
            val previous = target.readFully()
            val backup = AtomicFile(File(context.filesDir, "pass-vault-previous-v1.json"))
            val backupOutput = backup.startWrite()
            try {
                backupOutput.write(previous)
                backup.finishWrite(backupOutput)
            } catch (error: Exception) {
                backup.failWrite(backupOutput)
                throw error
            }
        }
        val output = target.startWrite()
        try {
            output.write(encoded)
            target.finishWrite(output)
        } catch (error: Exception) {
            target.failWrite(output)
            throw error
        } finally {
            encoded.fill(0)
        }
    }
}
