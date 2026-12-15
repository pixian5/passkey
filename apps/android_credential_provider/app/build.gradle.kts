plugins {
    id("com.android.application")
}

android {
    namespace = "com.pass.credentialprovider"
    compileSdk = 36
    ndkVersion = "29.0.14206865"

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    val nativeEnabled = !providers.gradleProperty("passUnitTestsOnly").isPresent
    defaultConfig {
        applicationId = "com.pass.credentialprovider"
        minSdk = 34
        targetSdk = 36
        versionCode = 237
        versionName = "2.3.7"
        ndk { abiFilters += listOf("arm64-v8a", "x86_64") }
        if (nativeEnabled) { externalNativeBuild { cmake { cppFlags += "-std=c++17" } } }
    }
    if (nativeEnabled) { externalNativeBuild { cmake { path = file("src/main/cpp/CMakeLists.txt"); version = "3.22.1" } } }
}

val buildRustAndroid = tasks.register("buildRustAndroid") {
    val repository = rootProject.projectDir.parentFile.parentFile
    inputs.dir(repository.resolve("core/pass_core/crates"))
    inputs.file(repository.resolve("core/pass_core/Cargo.lock"))
    outputs.files(listOf("aarch64-linux-android", "x86_64-linux-android").map {
        repository.resolve("core/pass_core/target/$it/release/libpass_core_ffi.a")
    })
    doLast {
        val sdk = System.getenv("ANDROID_HOME") ?: System.getenv("ANDROID_SDK_ROOT")
            ?: error("需要 ANDROID_HOME 指向已安装的 Android SDK")
        val ndkRoot = file("$sdk/ndk/29.0.14206865")
        check(ndkRoot.isDirectory) { "需要 Android NDK 29.0.14206865" }
        val platform = if (System.getProperty("os.name").startsWith("Windows")) "windows-x86_64"
            else if (System.getProperty("os.name").startsWith("Mac")) "darwin-x86_64" else "linux-x86_64"
        val suffix = if (platform.startsWith("windows")) ".cmd" else ""
        for (target in listOf("aarch64-linux-android", "x86_64-linux-android")) {
            val command = listOf("cargo", "build", "--manifest-path",
                repository.resolve("core/pass_core/Cargo.toml").absolutePath,
                "-p", "pass-core-ffi", "--target", target, "--release", "--locked")
            val builder = ProcessBuilder(command).directory(repository).inheritIO()
            builder.environment()["CARGO_TARGET_${target.uppercase().replace('-', '_')}_LINKER"] =
                ndkRoot.resolve("toolchains/llvm/prebuilt/$platform/bin/${target}34-clang$suffix").absolutePath
            check(builder.start().waitFor() == 0) { "安卓 Rust 核心构建失败：$target" }
        }
    }
}
if (!providers.gradleProperty("passUnitTestsOnly").isPresent) {
    tasks.named("preBuild").configure { dependsOn(buildRustAndroid) }
} else {
    // 仅本机 JVM 单测可省略 NDK；明确禁止用此模式生成缺少核心的 APK。
    tasks.matching { it.name.startsWith("assemble") || it.name.matches(Regex("bundle(Debug|Release)")) || it.name.matches(Regex("package(Debug|Release)")) }.configureEach {
        doFirst { error("passUnitTestsOnly 只能运行 JVM 单元测试，不能打包") }
    }
}

dependencies {
    implementation("androidx.credentials:credentials:1.7.0-alpha02")
    implementation("androidx.core:core-ktx:1.17.0")
    implementation("androidx.work:work-runtime-ktx:2.11.0")

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20260719")
}
