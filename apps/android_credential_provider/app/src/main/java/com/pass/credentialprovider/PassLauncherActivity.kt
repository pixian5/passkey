package com.pass.credentialprovider

import android.app.Activity
import android.content.Intent
import android.os.Bundle

/** 公共启动入口只打开无外部参数的设置，凭据结果 Activity 保持私有。 */
class PassLauncherActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        startActivity(Intent(this, PassCredentialSettingsActivity::class.java))
        finish()
    }
}
