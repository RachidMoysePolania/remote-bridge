import Foundation
import SwiftUI

#if canImport(UIKit)
import UIKit
#endif

#if canImport(RemoteBridgeMobileFFI)
import RemoteBridgeMobileFFI
#endif

/// Thread-safe handle wrapper for the C-ABI `RbEngine` pointer from `mobile-core`.
private final class EngineBox: @unchecked Sendable {
    #if canImport(RemoteBridgeMobileFFI)
    let ptr: OpaquePointer?
    init(dataDir: String, sharedDir: String, deviceName: String) {
        self.ptr = rb_engine_new(dataDir, sharedDir, deviceName, "ios")
    }
    deinit {
        if let p = ptr {
            rb_engine_free(p)
        }
    }
    #else
    init(dataDir: String, sharedDir: String, deviceName: String) {}
    #endif
}

/// Sendable weak reference wrapper for Swift 6.0 strict concurrency callbacks.
private final class WeakBox<T: AnyObject>: @unchecked Sendable {
    weak var value: T?
    init(_ value: T) { self.value = value }
}

/// Thread-safe task container so `@MainActor` `BridgeViewModel.deinit` stays strictly `nonisolated` in Swift 6.0+.
private final class TaskBag: @unchecked Sendable {
    private let lock = NSLock()
    private var tasks: [Task<Void, Never>] = []

    func store(_ task: Task<Void, Never>) {
        lock.withLock { tasks.append(task) }
    }

    func cancelAll() {
        let toCancel = lock.withLock {
            let copy = tasks
            tasks.removeAll()
            return copy
        }
        for t in toCancel { t.cancel() }
    }
}

@MainActor
final class BridgeViewModel: ObservableObject {
    // Connection form
    @Published var connectionMethod: ConnectionMethod
    @Published private var addresses: [ConnectionMethod: String]
    var addressInput: String {
        get { addresses[connectionMethod] ?? "" }
        set { addresses[connectionMethod] = newValue }
    }
    @Published var tokenInput: String = ""
    @Published var fingerprintInput: String = ""
    @Published var trustNewCert: Bool = false
    @Published var enableClientMode: Bool = true
    @Published var enableControllerMode: Bool = true

    // Runtime state
    @Published var status: MobileStatus = MobileStatus()
    @Published var bannerMessage: String? = nil
    @Published var isBusy: Bool = false
    @Published var rustCoreLinked: Bool = false
    @Published var isScreenSharing: Bool = false
    @Published var remoteCursorNorm: CGPoint? = nil
    @Published var remoteInputHint: String? = nil

    // Controller state
    @Published var clients: [RemoteClient] = []
    @Published var selectedClientId: String? = nil

    // Remote Desktop state
    @Published var rdpJpegData: Data? = nil
    @Published var rdpQuality: String = "auto"

    // Terminal state
    @Published var terminalText: String = ""

    // Remote Files state
    @Published var currentRemotePath: String = ""
    @Published var remoteFiles: [RemoteFileEntry] = []
    @Published var lastDownloadedFileURL: URL? = nil

    let sharedDirURL: URL
    private let downloadsDirURL: URL
    private let engineBox: EngineBox
    private let screenStreamer = IOSScreenStreamer()
    private let taskBag = TaskBag()
    private var lastLocalClipboard: String = ""

    init() {
        self.connectionMethod = ConnectionStore.method()
        self.addresses = ConnectionStore.addresses()

        let fm = FileManager.default
        let docs = fm.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? fm.temporaryDirectory
        let appSupport = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? docs

        let dataDir = appSupport.appendingPathComponent("RemoteBridgeData", isDirectory: true)
        let sharedDir = docs.appendingPathComponent("RemoteBridgeShared", isDirectory: true)
        let downloadsDir = docs.appendingPathComponent("RemoteBridgeDownloads", isDirectory: true)
        try? fm.createDirectory(at: dataDir, withIntermediateDirectories: true)
        try? fm.createDirectory(at: sharedDir, withIntermediateDirectories: true)
        try? fm.createDirectory(at: downloadsDir, withIntermediateDirectories: true)

        self.sharedDirURL = sharedDir
        self.downloadsDirURL = downloadsDir

        #if canImport(UIKit)
        UIDevice.current.isBatteryMonitoringEnabled = true
        let devName = UIDevice.current.name
        #else
        let devName = Host.current().localizedName ?? "Apple Device"
        #endif

        self.engineBox = EngineBox(
            dataDir: dataDir.path,
            sharedDir: sharedDir.path,
            deviceName: devName
        )

        #if canImport(RemoteBridgeMobileFFI)
        self.rustCoreLinked = (self.engineBox.ptr != nil)
        #else
        self.rustCoreLinked = false
        self.bannerMessage = "UI preview build (no XCFramework linked). Run build-xcframework.sh on macOS or download the CI XCFramework artifact into mobile/ios/Frameworks/."
        #endif

        startPolling()
    }

    deinit {
        taskBag.cancelAll()
        screenStreamer.stop()
    }

    private func startPolling() {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        taskBag.store(Task { [weak self] in
            var tick = 0
            while !Task.isCancelled {
                guard let self else { break }
                if let ptr = box.ptr {
                    if let json = Self.takeCString(rb_status_json(ptr)),
                       let env = try? JSONDecoder().decode(FfiEnvelope<MobileStatus>.self, from: Data(json.utf8)),
                       let st = env.data {
                        if self.isBusy && st.awaiting_approval {
                            self.bannerMessage = "Waiting for approval on the server. Approve this device there, or cancel and check the token."
                        } else if st.connection_lost && !self.status.connection_lost {
                            self.bannerMessage = "Lost the connection to the server. Tap Connect to try again."
                        }
                        self.status = st
                    }

                    if self.status.client_connected && tick % 6 == 0 {
                        self.pushDeviceTelemetry()
                    }

                    if self.status.client_connected {
                        if let incoming = Self.takeCString(rb_poll_incoming_clipboard(ptr)),
                           incoming != self.lastLocalClipboard {
                            self.lastLocalClipboard = incoming
                            self.writeSystemClipboard(incoming)
                        }
                        if tick % 4 == 0,
                           let current = self.readSystemClipboard(),
                           !current.isEmpty,
                           current != self.lastLocalClipboard {
                            self.lastLocalClipboard = current
                            rb_push_local_clipboard(ptr, current)
                        }
                    }

                    if self.status.terminal_active,
                       let chunk = Self.takeCString(rb_terminal_poll_output(ptr)),
                       !chunk.isEmpty {
                        let combined = self.terminalText + chunk
                        if combined.count > 40_000 {
                            self.terminalText = String(combined.suffix(40_000))
                        } else {
                            self.terminalText = combined
                        }
                    }
                }
                tick += 1
                try? await Task.sleep(nanoseconds: 500_000_000)
            }
        })

        taskBag.store(Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { break }
                if self.status.rdp_active, let ptr = box.ptr {
                    let buf = rb_rdp_poll_jpeg(ptr)
                    if let rawPtr = buf.ptr, buf.len > 0 {
                        let data = Data(bytes: rawPtr, count: buf.len)
                        rb_free_bytes(buf)
                        self.rdpJpegData = data
                    }
                    try? await Task.sleep(nanoseconds: 33_000_000)
                } else {
                    try? await Task.sleep(nanoseconds: 250_000_000)
                }
            }
        })

        taskBag.store(Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { break }
                if self.status.client_connected, let ptr = box.ptr {
                    if let raw = Self.takeCString(rb_poll_incoming_rdp_inputs_json(ptr)),
                       let env = try? JSONDecoder().decode(FfiEnvelope<[IncomingRdpInput]>.self, from: Data(raw.utf8)),
                       let events = env.data,
                       !events.isEmpty {
                        for ev in events {
                            self.handleIncomingRemoteInput(ev)
                        }
                    }
                    try? await Task.sleep(nanoseconds: 35_000_000)
                } else {
                    try? await Task.sleep(nanoseconds: 250_000_000)
                }
            }
        })
        #endif
    }

    private func handleIncomingRemoteInput(_ ev: IncomingRdpInput) {
        switch ev.kind {
        case "MouseMove":
            if let x = ev.x_norm, let y = ev.y_norm {
                remoteCursorNorm = CGPoint(x: CGFloat(x), y: CGFloat(y))
            }
        case "MouseDown":
            if let cur = remoteCursorNorm {
                remoteInputHint = String(format: "Server click at (%.0f%%, %.0f%%)", cur.x * 100, cur.y * 100)
            }
        case "PasteText":
            if let text = ev.text, !text.isEmpty {
                writeSystemClipboard(text)
                remoteInputHint = "Copied text from Server to iPhone clipboard"
            }
        case "KeyChar":
            if let ch = ev.ch, !ch.isEmpty {
                let existing = readSystemClipboard() ?? ""
                writeSystemClipboard(existing + ch)
                remoteInputHint = "Server typed: \(ch) (copied to clipboard)"
            }
        default:
            break
        }
    }

    func startScreenShare() {
        let box = self.engineBox
        let weakSelf = WeakBox(self)
        screenStreamer.start(
            onFrame: { width, height, jpeg in
                #if canImport(RemoteBridgeMobileFFI)
                guard let ptr = box.ptr, !jpeg.isEmpty else { return }
                jpeg.withUnsafeBytes { rawBuf in
                    if let base = rawBuf.bindMemory(to: UInt8.self).baseAddress {
                        rb_push_screen_frame(ptr, width, height, base, jpeg.count)
                    }
                }
                #else
                _ = (box, width, height, jpeg)
                #endif
            },
            onResult: { active, msg in
                Task { @MainActor in
                    weakSelf.value?.isScreenSharing = active
                    weakSelf.value?.bannerMessage = msg
                }
            }
        )
    }

    func stopScreenShare() {
        screenStreamer.stop()
        isScreenSharing = false
        remoteCursorNorm = nil
        bannerMessage = "iPhone screen sharing stopped"
    }

    #if canImport(RemoteBridgeMobileFFI)
    nonisolated private static func takeCString(_ ptr: UnsafeMutablePointer<CChar>?) -> String? {
        guard let ptr else { return nil }
        defer { rb_free_string(ptr) }
        return String(cString: ptr)
    }
    #endif

    private func pushDeviceTelemetry() {
        #if canImport(RemoteBridgeMobileFFI)
        guard let ptr = engineBox.ptr else { return }
        let memTotalMb = ProcessInfo.processInfo.physicalMemory / (1024 * 1024)
        let attrs = try? FileManager.default.attributesOfFileSystem(forPath: NSHomeDirectory())
        let diskTotalGb = ((attrs?[.systemSize] as? UInt64) ?? 0) / (1024 * 1024 * 1024)
        let diskFreeGb = ((attrs?[.systemFreeSize] as? UInt64) ?? 0) / (1024 * 1024 * 1024)

        var batteryPct: Int32 = -1
        var charging: Int32 = -1
        #if canImport(UIKit)
        let level = UIDevice.current.batteryLevel
        if level >= 0 {
            batteryPct = Int32(min(100, max(0, Int(level * 100))))
        }
        switch UIDevice.current.batteryState {
        case .charging, .full: charging = 1
        case .unplugged: charging = 0
        default: charging = -1
        }
        #endif

        rb_update_telemetry(
            ptr,
            0.0,
            0,
            memTotalMb,
            diskFreeGb,
            diskTotalGb,
            batteryPct,
            charging
        )
        #endif
    }

    private func readSystemClipboard() -> String? {
        #if canImport(UIKit)
        return UIPasteboard.general.string
        #else
        return nil
        #endif
    }

    private func writeSystemClipboard(_ text: String) {
        #if canImport(UIKit)
        UIPasteboard.general.string = text
        #endif
    }

    func connect() {
        #if canImport(RemoteBridgeMobileFFI)
        guard engineBox.ptr != nil else {
            bannerMessage = "Rust mobile-core engine not initialized"
            return
        }
        guard let target = connectionMethod.target(for: addressInput) else {
            bannerMessage = "Enter the server's public URL first"
            return
        }
        ConnectionStore.save(method: connectionMethod, addresses: addresses)
        let token = tokenInput.trimmingCharacters(in: .whitespacesAndNewlines)
        let fp = fingerprintInput.trimmingCharacters(in: .whitespacesAndNewlines)
        let trust = trustNewCert
        let cMode = enableClientMode
        let ctrlMode = enableControllerMode

        isBusy = true
        bannerMessage = target == "auto"
            ? "Searching for the server on this network..."
            : "Connecting to \(target)..."

        let box = self.engineBox
        Task { @MainActor [weak self] in
            let raw = await Task.detached {
                box.ptr.flatMap { p in
                    BridgeViewModel.takeCString(rb_connect(p, target, token, fp, trust, cMode, ctrlMode))
                } ?? "{\"ok\":false,\"error\":\"Engine unavailable\"}"
            }.value
            guard let self else { return }
            let env = try? JSONDecoder().decode(FfiEnvelope<String>.self, from: Data(raw.utf8))
            self.isBusy = false
            if let env, env.ok {
                self.bannerMessage = env.data ?? "Connected"
                if ctrlMode { self.refreshClients() }
            } else {
                self.bannerMessage = "Error: \(env?.error ?? raw)"
            }
        }
        #else
        bannerMessage = "Add RemoteBridgeMobileFFI.xcframework to mobile/ios/Frameworks/ to enable live QUIC connections."
        #endif
    }

    func disconnect() {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task.detached {
            if let ptr = box.ptr {
                rb_disconnect(ptr)
            }
        }
        #endif
        clients = []
        selectedClientId = nil
        rdpJpegData = nil
        remoteFiles = []
        bannerMessage = "Disconnected"
    }

    func refreshClients() {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task { @MainActor [weak self] in
            let rawOpt = await Task.detached { () -> String? in
                guard let ptr = box.ptr else { return nil }
                return BridgeViewModel.takeCString(rb_list_clients_json(ptr))
            }.value
            guard let self, let raw = rawOpt else { return }
            let env = try? JSONDecoder().decode(FfiEnvelope<[RemoteClient]>.self, from: Data(raw.utf8))
            if let env, env.ok, let list = env.data {
                self.clients = list
                if self.selectedClientId == nil, let first = list.first {
                    self.selectedClientId = first.id
                }
            } else {
                self.bannerMessage = "List devices failed: \(env?.error ?? raw)"
            }
        }
        #endif
    }

    func selectClient(_ id: String) {
        selectedClientId = id
        currentRemotePath = ""
        remoteFiles = []
    }

    func sendPower(targetId: String, action: String) {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task { @MainActor [weak self] in
            let rawOpt = await Task.detached { () -> String? in
                guard let ptr = box.ptr else { return nil }
                return BridgeViewModel.takeCString(rb_send_power(ptr, targetId, action))
            }.value
            guard let self, let raw = rawOpt else { return }
            let env = try? JSONDecoder().decode(FfiEnvelope<String>.self, from: Data(raw.utf8))
            self.bannerMessage = (env?.ok == true)
                ? (env?.data ?? "Power command sent")
                : "Power failed: \(env?.error ?? raw)"
        }
        #endif
    }

    func openRdp(targetId: String) {
        selectedClientId = targetId
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task { @MainActor [weak self] in
            let rawOpt = await Task.detached { () -> String? in
                guard let ptr = box.ptr else { return nil }
                return BridgeViewModel.takeCString(rb_rdp_open(ptr, targetId))
            }.value
            guard let self, let raw = rawOpt else { return }
            let env = try? JSONDecoder().decode(FfiEnvelope<String>.self, from: Data(raw.utf8))
            self.bannerMessage = (env?.ok == true)
                ? "Remote Desktop started"
                : "RDP failed: \(env?.error ?? raw)"
        }
        #endif
    }

    func closeRdp() {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task.detached {
            if let ptr = box.ptr { rb_rdp_close(ptr) }
        }
        #endif
        rdpJpegData = nil
    }

    func rdpTap(xNorm: Float, yNorm: Float, rightClick: Bool = false) {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        let btn: UInt8 = rightClick ? 1 : 0
        Task.detached {
            guard let ptr = box.ptr else { return }
            rb_rdp_mouse_move(ptr, xNorm, yNorm)
            rb_rdp_mouse_button(ptr, btn, true)
            try? await Task.sleep(nanoseconds: 35_000_000)
            rb_rdp_mouse_button(ptr, btn, false)
        }
        #endif
    }

    func rdpMove(xNorm: Float, yNorm: Float) {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task.detached {
            if let ptr = box.ptr { rb_rdp_mouse_move(ptr, xNorm, yNorm) }
        }
        #endif
    }

    func rdpScroll(dx: Float, dy: Float) {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task.detached {
            if let ptr = box.ptr { rb_rdp_scroll(ptr, dx, dy) }
        }
        #endif
    }

    func rdpSendText(_ text: String) {
        guard !text.isEmpty else { return }
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task.detached {
            if let ptr = box.ptr { rb_rdp_send_text(ptr, text) }
        }
        #endif
    }

    func rdpSpecialKey(_ keyName: String) {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task.detached {
            if let ptr = box.ptr { rb_rdp_special_key(ptr, keyName) }
        }
        #endif
    }

    func setRdpQuality(_ quality: String) {
        rdpQuality = quality
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task.detached {
            if let ptr = box.ptr { rb_rdp_set_quality(ptr, quality) }
        }
        #endif
    }

    func openTerminal(targetId: String) {
        selectedClientId = targetId
        terminalText = ""
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task { @MainActor [weak self] in
            let rawOpt = await Task.detached { () -> String? in
                guard let ptr = box.ptr else { return nil }
                return BridgeViewModel.takeCString(rb_terminal_open(ptr, targetId))
            }.value
            guard let self, let raw = rawOpt else { return }
            let env = try? JSONDecoder().decode(FfiEnvelope<String>.self, from: Data(raw.utf8))
            self.bannerMessage = (env?.ok == true)
                ? "Terminal session opened"
                : "Terminal failed: \(env?.error ?? raw)"
        }
        #endif
    }

    func sendTerminalCommand(_ cmd: String) {
        let trimmed = cmd.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task { @MainActor [weak self] in
            let rawOpt = await Task.detached { () -> String? in
                guard let ptr = box.ptr else { return nil }
                return BridgeViewModel.takeCString(rb_terminal_send(ptr, trimmed))
            }.value
            guard let self, let raw = rawOpt else { return }
            let env = try? JSONDecoder().decode(FfiEnvelope<Bool>.self, from: Data(raw.utf8))
            if env?.ok != true {
                self.bannerMessage = "Terminal error: \(env?.error ?? raw)"
            }
        }
        #endif
    }

    func interruptTerminal() {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task.detached {
            if let ptr = box.ptr {
                _ = Self.takeCString(rb_terminal_interrupt(ptr))
            }
        }
        #endif
    }

    func closeTerminal() {
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task.detached {
            if let ptr = box.ptr { rb_terminal_close(ptr) }
        }
        #endif
    }

    func loadRemoteFiles(relPath: String? = nil) {
        guard let targetId = selectedClientId else { return }
        let pathToLoad = relPath ?? currentRemotePath
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task { @MainActor [weak self] in
            let rawOpt = await Task.detached { () -> String? in
                guard let ptr = box.ptr else { return nil }
                return BridgeViewModel.takeCString(rb_list_remote_files_json(ptr, targetId, pathToLoad))
            }.value
            guard let self, let raw = rawOpt else { return }
            let env = try? JSONDecoder().decode(FfiEnvelope<FileListEnumPayload>.self, from: Data(raw.utf8))
            if let okPayload = env?.data?.Ok {
                self.currentRemotePath = okPayload.rel_path
                self.remoteFiles = okPayload.entries
            } else {
                let errMsg = env?.data?.Err ?? env?.error ?? raw
                self.bannerMessage = "Files failed: \(errMsg)"
            }
        }
        #endif
    }

    func downloadRemoteFile(_ entry: RemoteFileEntry) {
        guard let targetId = selectedClientId else { return }
        let rel = currentRemotePath.isEmpty ? entry.name : "\(currentRemotePath)/\(entry.name)"
        let dest = downloadsDirURL.appendingPathComponent(entry.name)
        bannerMessage = "Downloading \(entry.name)..."
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        let entryName = entry.name
        Task { @MainActor [weak self] in
            let rawOpt = await Task.detached { () -> String? in
                guard let ptr = box.ptr else { return nil }
                return BridgeViewModel.takeCString(rb_download_remote_file(ptr, targetId, rel, dest.path))
            }.value
            guard let self, let raw = rawOpt else { return }
            let env = try? JSONDecoder().decode(FfiEnvelope<UInt64>.self, from: Data(raw.utf8))
            if let env, env.ok, let bytes = env.data {
                self.lastDownloadedFileURL = dest
                self.bannerMessage = "Downloaded \(entryName) (\(formatByteSize(bytes)))"
            } else {
                self.bannerMessage = "Download failed: \(env?.error ?? raw)"
            }
        }
        #endif
    }

    func uploadLocalFile(url: URL) {
        guard let targetId = selectedClientId else { return }
        let relDir = currentRemotePath
        let accessed = url.startAccessingSecurityScopedResource()
        let tempCopy = FileManager.default.temporaryDirectory.appendingPathComponent(url.lastPathComponent)
        do {
            if FileManager.default.fileExists(atPath: tempCopy.path) {
                try FileManager.default.removeItem(at: tempCopy)
            }
            try FileManager.default.copyItem(at: url, to: tempCopy)
        } catch {
            if accessed { url.stopAccessingSecurityScopedResource() }
            bannerMessage = "Could not read file: \(error.localizedDescription)"
            return
        }
        if accessed { url.stopAccessingSecurityScopedResource() }

        bannerMessage = "Uploading \(tempCopy.lastPathComponent)..."
        #if canImport(RemoteBridgeMobileFFI)
        let box = self.engineBox
        Task { @MainActor [weak self] in
            let rawOpt = await Task.detached { () -> String? in
                defer { try? FileManager.default.removeItem(at: tempCopy) }
                guard let ptr = box.ptr else { return nil }
                return BridgeViewModel.takeCString(rb_upload_remote_file(ptr, targetId, relDir, tempCopy.path))
            }.value
            guard let self, let raw = rawOpt else { return }
            let env = try? JSONDecoder().decode(FfiEnvelope<String>.self, from: Data(raw.utf8))
            if let env, env.ok {
                self.bannerMessage = env.data ?? "Uploaded"
                self.loadRemoteFiles(relPath: relDir)
            } else {
                self.bannerMessage = "Upload failed: \(env?.error ?? raw)"
            }
        }
        #else
        try? FileManager.default.removeItem(at: tempCopy)
        #endif
    }
}
