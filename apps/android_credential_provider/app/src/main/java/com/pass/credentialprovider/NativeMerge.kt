package com.pass.credentialprovider

/** 共享 Rust 核心，禁止在安卓另写一套字段合并。 */
object NativeMerge {
    init { System.loadLibrary("pass_android") }
    external fun merge(local: String, remote: String): String
    external fun safety(local: String, remote: String, merged: String): String
}
