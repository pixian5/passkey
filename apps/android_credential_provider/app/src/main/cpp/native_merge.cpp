#include <jni.h>
#include <string>
#include <algorithm>

// GetStringUTFChars 使用 Modified UTF-8，会破坏 emoji；经 Java UTF-8 编码保持契约字节一致。
static std::string utf8(JNIEnv* env, jstring input) {
    jclass type = env->FindClass("java/lang/String");
    jmethodID encode = env->GetMethodID(type, "getBytes", "(Ljava/lang/String;)[B");
    jstring charset = env->NewStringUTF("UTF-8");
    auto bytes = static_cast<jbyteArray>(env->CallObjectMethod(input, encode, charset));
    std::string result(env->GetArrayLength(bytes), '\0');
    env->GetByteArrayRegion(bytes, 0, static_cast<jsize>(result.size()), reinterpret_cast<jbyte*>(result.data()));
    env->DeleteLocalRef(bytes); env->DeleteLocalRef(charset); env->DeleteLocalRef(type);
    return result;
}

static jstring output_string(JNIEnv* env, const char* input) {
    jclass type = env->FindClass("java/lang/String");
    jmethodID init = env->GetMethodID(type, "<init>", "([BLjava/lang/String;)V");
    const auto length = static_cast<jsize>(std::char_traits<char>::length(input));
    jbyteArray bytes = env->NewByteArray(length);
    env->SetByteArrayRegion(bytes, 0, length, reinterpret_cast<const jbyte*>(input));
    jstring charset = env->NewStringUTF("UTF-8");
    auto result = static_cast<jstring>(env->NewObject(type, init, bytes, charset));
    env->DeleteLocalRef(bytes); env->DeleteLocalRef(charset); env->DeleteLocalRef(type);
    return result;
}

extern "C" char* pass_core_merge_sync_payloads_json(const char*, const char*);
extern "C" char* pass_core_evaluate_sync_safety_json(const char*, const char*, const char*, const char*);
extern "C" void pass_core_string_free(char*);

// JNI 仅传递 JSON，合并和墓碑裁决全部由同一 Rust 核心执行。
extern "C" JNIEXPORT jstring JNICALL
Java_com_pass_credentialprovider_NativeMerge_merge(JNIEnv* env, jobject, jstring local, jstring remote) {
    std::string a = utf8(env, local), b = utf8(env, remote);
    char* result = pass_core_merge_sync_payloads_json(a.c_str(), b.c_str());
    std::fill(a.begin(), a.end(), '\0'); std::fill(b.begin(), b.end(), '\0');
    if (!result) {
        env->ThrowNew(env->FindClass("java/lang/IllegalStateException"), "Rust merge failed");
        return nullptr;
    }
    jstring output = output_string(env, result);
    pass_core_string_free(result);
    return output;
}

extern "C" JNIEXPORT jstring JNICALL
Java_com_pass_credentialprovider_NativeMerge_safety(JNIEnv* env, jobject, jstring local, jstring remote, jstring merged) {
    std::string a = utf8(env, local), b = utf8(env, remote), c = utf8(env, merged);
    char* result = pass_core_evaluate_sync_safety_json(a.c_str(), b.c_str(), c.c_str(), "merge");
    std::fill(a.begin(), a.end(), '\0'); std::fill(b.begin(), b.end(), '\0'); std::fill(c.begin(), c.end(), '\0');
    if (!result) {
        env->ThrowNew(env->FindClass("java/lang/IllegalStateException"), "Rust safety failed");
        return nullptr;
    }
    jstring output = output_string(env, result);
    pass_core_string_free(result);
    return output;
}
