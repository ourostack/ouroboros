import Foundation
import OuroCompanion
import Security

enum OuroCredentialStore {
    private static let service = "bot.ouroboros.daemon"
    private static let account = "control-api-bearer-token"

    static func load() throws -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess else {
            throw OuroDaemonError.invalidConfiguration("Keychain could not read the daemon token (status \(status)). Check Keychain access and try again.")
        }
        guard let data = result as? Data, let token = String(data: data, encoding: .utf8) else {
            throw OuroDaemonError.invalidResponse("Keychain returned an invalid daemon token. Re-enter the token and connect again.")
        }
        return token
    }

    static func save(_ token: String) throws {
        guard !token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OuroDaemonError.invalidConfiguration("Enter the local daemon bearer token.")
        }
        let key: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        let data = Data(token.utf8)
        let update = SecItemUpdate(key as CFDictionary, [kSecValueData as String: data] as CFDictionary)
        if update == errSecItemNotFound {
            var insert = key
            insert[kSecValueData as String] = data
            let status = SecItemAdd(insert as CFDictionary, nil)
            guard status == errSecSuccess else {
                throw OuroDaemonError.invalidConfiguration("Keychain could not store the daemon token (status \(status)). Check Keychain access and try again.")
            }
        } else if update != errSecSuccess {
            throw OuroDaemonError.invalidConfiguration("Keychain could not update the daemon token (status \(update)). Check Keychain access and try again.")
        }
    }
}
