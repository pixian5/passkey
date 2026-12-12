import Foundation
import LocalAuthentication
import Security

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data((message + "\n").utf8))
    exit(1)
}

let args = CommandLine.arguments
let context = LAContext()
context.localizedFallbackTitle = "输入主密码"
var availabilityError: NSError?

if args.contains("--check") {
    guard context.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: &availabilityError) else {
        fail(availabilityError?.localizedDescription ?? "当前设备不支持生物识别")
    }
    exit(0)
}

guard args.count == 3 else { fail("指纹钥匙串命令参数无效") }
let operation = args[1]
let service = args[2]
let query: [String: Any] = [
    kSecClass as String: kSecClassGenericPassword,
    kSecAttrService as String: service,
    kSecAttrAccount as String: "vault-session",
]

if operation == "--delete" {
    let status = SecItemDelete(query as CFDictionary)
    guard status == errSecSuccess || status == errSecItemNotFound else { fail("删除指纹凭据失败") }
    exit(0)
}

if operation == "--store" {
    // 会话密钥只从标准输入传入，系统钥匙串负责设备绑定和指纹访问控制。
    let data = FileHandle.standardInput.readDataToEndOfFile()
    guard data.count > 0 && data.count <= 128 else { fail("指纹会话密钥长度无效") }
    var accessError: Unmanaged<CFError>?
    guard let access = SecAccessControlCreateWithFlags(
        nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, .biometryCurrentSet, &accessError
    ) else { fail("创建指纹访问控制失败") }
    SecItemDelete(query as CFDictionary)
    var item = query
    item[kSecAttrAccessControl as String] = access
    item[kSecValueData as String] = data
    let status = SecItemAdd(item as CFDictionary, nil)
    guard status == errSecSuccess else { fail("保存指纹凭据失败 \(status)") }
    exit(0)
}

if operation == "--load" {
    var request = query
    request[kSecReturnData as String] = true
    request[kSecMatchLimit as String] = kSecMatchLimitOne
    context.localizedReason = "解锁 Pass Desktop"
    request[kSecUseAuthenticationContext as String] = context
    var result: CFTypeRef?
    let status = SecItemCopyMatching(request as CFDictionary, &result)
    guard status == errSecSuccess, let data = result as? Data else {
        fail("读取指纹凭据失败，请使用主密码 \(status)")
    }
    FileHandle.standardOutput.write(data)
    exit(0)
}
fail("未知指纹操作")
