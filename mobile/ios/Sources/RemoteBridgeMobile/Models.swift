import Foundation

struct MobileStatus: Codable, Sendable {
    var client_connected: Bool = false
    var controller_connected: Bool = false
    var target: String = ""
    var fingerprint: String? = nil
    var last_error: String? = nil
    var terminal_active: Bool = false
    var rdp_active: Bool = false
    var screen_sharing_requested: Bool = false
    /// Nil until the Rust core has reported once.
    var tailscale_active: Bool? = nil
    var awaiting_approval: Bool = false
    var connection_lost: Bool = false
}

struct IncomingRdpInput: Codable, Sendable {
    var kind: String
    var x_norm: Float?
    var y_norm: Float?
    var button: UInt8?
    var dx: Float?
    var dy: Float?
    var ch: String?
    var key: String?
    var text: String?
    var name: String?
    var action: String?
}

struct TelemetryInfo: Codable, Sendable {
    var cpu_percent: Float
    var mem_used_mb: UInt64
    var mem_total_mb: UInt64
    var disk_free_gb: UInt64
    var disk_total_gb: UInt64
    var battery_percent: UInt8?
    var charging: Bool?
}

struct RemoteClient: Codable, Identifiable, Sendable {
    var id: String
    var hostname: String
    var os: String
    var rtt_ms: UInt64
    var telemetry: TelemetryInfo?
    var socks_active: Bool
    var clipboard_active: Bool
}

struct RemoteFileEntry: Codable, Identifiable, Sendable {
    var id: String { "\(is_dir):\(name)" }
    var name: String
    var is_dir: Bool
    var size: UInt64
    var modified_secs: UInt64
}

struct FileListOkPayload: Codable, Sendable {
    var rel_path: String
    var entries: [RemoteFileEntry]
}

struct FileListEnumPayload: Codable, Sendable {
    var Ok: FileListOkPayload?
    var Err: String?
}

struct FfiEnvelope<T: Decodable & Sendable>: Decodable, Sendable {
    var ok: Bool
    var data: T?
    var error: String?
}

func formatByteSize(_ bytes: UInt64) -> String {
    let gb: Double = 1_073_741_824
    let mb: Double = 1_048_576
    let kb: Double = 1_024
    let value = Double(bytes)
    if value >= gb {
        return String(format: "%.1f GB", value / gb)
    } else if value >= mb {
        return String(format: "%.1f MB", value / mb)
    } else if value >= kb {
        return String(format: "%.1f KB", value / kb)
    } else {
        return "\(bytes) B"
    }
}
