import Foundation

enum ConnectionMethod: String, CaseIterable, Identifiable, Sendable {
    case tailscale, lan, publicURL

    var id: String { rawValue }

    var label: String {
        switch self {
        case .tailscale: return "Tailscale"
        case .lan: return "Local"
        case .publicURL: return "Public URL"
        }
    }

    var fieldLabel: String {
        switch self {
        case .tailscale: return "Tailscale IP or name"
        case .lan: return "Local IP (empty = search)"
        case .publicURL: return "Relay URL"
        }
    }

    var help: String {
        switch self {
        case .tailscale:
            return "Copy the address from the server's Tailscale card, for example 100.101.102.103 or my-pc.tail1234.ts.net. Works from any network. Leave it empty to search this Wi-Fi."
        case .lan:
            return "For a device on the same Wi-Fi as the server. Enter its address, for example 192.168.1.50, or leave it empty to search. iOS can block the search; if nothing is found, enter the address."
        case .publicURL:
            return "The https:// address shown by the server when its public tunnel is on."
        }
    }

    /// The target string `mobile-core` expects, or nil when an address is still needed.
    func target(for address: String) -> String? {
        let trimmed = address.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { return trimmed }
        return self == .publicURL ? nil : "auto"
    }
}

/// Remembers the method and each method's address. The token is never written to storage.
enum ConnectionStore {
    static func method() -> ConnectionMethod {
        UserDefaults.standard.string(forKey: "connection.method")
            .flatMap(ConnectionMethod.init(rawValue:)) ?? .tailscale
    }

    static func addresses() -> [ConnectionMethod: String] {
        Dictionary(uniqueKeysWithValues: ConnectionMethod.allCases.map {
            ($0, UserDefaults.standard.string(forKey: "connection.address.\($0.rawValue)") ?? "")
        })
    }

    static func save(method: ConnectionMethod, addresses: [ConnectionMethod: String]) {
        UserDefaults.standard.set(method.rawValue, forKey: "connection.method")
        for (key, value) in addresses {
            UserDefaults.standard.set(
                value.trimmingCharacters(in: .whitespacesAndNewlines),
                forKey: "connection.address.\(key.rawValue)"
            )
        }
    }
}
