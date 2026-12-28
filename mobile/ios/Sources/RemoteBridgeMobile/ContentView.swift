import SwiftUI
import UniformTypeIdentifiers

#if canImport(UIKit)
import UIKit
#endif

private enum AppTab: Hashable {
    case connect, devices, screen, terminal, files
}

struct ContentView: View {
    @StateObject private var vm = BridgeViewModel()
    @State private var activeTab: AppTab = .connect

    var body: some View {
        ZStack {
            VStack(spacing: 0) {
                if let msg = vm.bannerMessage {
                    HStack {
                        Text(msg)
                            .font(.caption)
                            .lineLimit(6)
                            .foregroundStyle(.white)
                        Spacer()
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 6)
                    .background(Color(white: 0.16))
                }

                TabView(selection: $activeTab) {
                    ConnectTabView(vm: vm)
                        .tabItem { Label("Connect", systemImage: "link") }
                        .tag(AppTab.connect)

                    DevicesTabView(
                        vm: vm,
                        onOpenScreen: { id in
                            vm.openRdp(targetId: id)
                            activeTab = .screen
                        },
                        onOpenTerminal: { id in
                            vm.openTerminal(targetId: id)
                            activeTab = .terminal
                        },
                        onOpenFiles: { id in
                            vm.selectClient(id)
                            vm.loadRemoteFiles(relPath: "")
                            activeTab = .files
                        }
                    )
                    .tabItem { Label("Devices", systemImage: "desktopcomputer") }
                    .tag(AppTab.devices)

                    RemoteDesktopTabView(vm: vm)
                        .tabItem { Label("Screen", systemImage: "display") }
                        .tag(AppTab.screen)

                    TerminalTabView(vm: vm)
                        .tabItem { Label("Terminal", systemImage: "terminal") }
                        .tag(AppTab.terminal)

                    FilesTabView(vm: vm)
                        .tabItem { Label("Files", systemImage: "folder") }
                        .tag(AppTab.files)
                }
                .tint(Color(red: 0.22, green: 0.74, blue: 0.97))
            }

            if let cursor = vm.remoteCursorNorm {
                GeometryReader { geo in
                    Circle()
                        .fill(Color.cyan.opacity(0.65))
                        .overlay(Circle().stroke(Color.white, lineWidth: 2))
                        .frame(width: 22, height: 22)
                        .position(
                            x: cursor.x * geo.size.width,
                            y: cursor.y * geo.size.height
                        )
                }
                .allowsHitTesting(false)
            }
        }
    }
}

private struct TailscaleOffNotice: View {
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label("Tailscale is off on this device", systemImage: "exclamationmark.triangle")
                .font(.subheadline.weight(.semibold))
            Text("Install or open Tailscale and turn it on, using the same account as the server. A server you already paired is still found on this Wi-Fi.")
                .font(.caption)
                .foregroundStyle(.secondary)
            // Tailscale has no supported URL scheme; its App Store page offers Open or Get.
            Link("Tailscale on the App Store", destination: URL(string: "https://apps.apple.com/app/tailscale/id1470499037")!)
                .font(.caption)
        }
    }
}

private struct ConnectTabView: View {
    @ObservedObject var vm: BridgeViewModel

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Picker("Connect with", selection: $vm.connectionMethod) {
                        ForEach(ConnectionMethod.allCases) { method in
                            Text(method.label).tag(method)
                        }
                    }
                    .pickerStyle(.segmented)

                    if vm.connectionMethod == .tailscale && vm.status.tailscale_active == false {
                        TailscaleOffNotice()
                    }

                    TextField(vm.connectionMethod.fieldLabel, text: $vm.addressInput)
                        .autocorrectionDisabled()
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        .keyboardType(.URL)
                        #endif
                } header: {
                    Text("Server")
                } footer: {
                    Text(vm.connectionMethod.help)
                }

                Section {
                    TextField("Auth Token (required for Controller Mode)", text: $vm.tokenInput)
                        .autocorrectionDisabled()
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        #endif

                    TextField("SHA-256 Fingerprint (optional TOFU pin)", text: $vm.fingerprintInput)
                        .autocorrectionDisabled()
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        #endif
                } header: {
                    Text("Pairing")
                } footer: {
                    Text("The token is not saved on this device. Enter it again after restarting the app.")
                }

                Section("Operating Modes") {
                    Toggle("Mobile Client Mode", isOn: $vm.enableClientMode)
                    Text("Expose iOS shared folder, clipboard, and battery/storage telemetry to your Server PC.")
                        .font(.caption)
                        .foregroundStyle(.secondary)

                    Toggle("Mobile Controller Mode", isOn: $vm.enableControllerMode)
                    Text("Control connected PCs: live Remote Desktop, Terminal, Files, and Power actions.")
                        .font(.caption)
                        .foregroundStyle(.secondary)

                    Toggle("Trust new or changed certificate", isOn: $vm.trustNewCert)
                }

                Section {
                    HStack {
                        Button(vm.isBusy ? "Connecting..." : "Connect") {
                            vm.connect()
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(vm.isBusy || (!vm.enableClientMode && !vm.enableControllerMode))

                        Spacer()

                        Button(vm.status.awaiting_approval ? "Cancel" : "Disconnect", role: .destructive) {
                            vm.disconnect()
                        }
                        .buttonStyle(.bordered)
                        .disabled(!vm.status.client_connected && !vm.status.controller_connected && !vm.status.awaiting_approval)
                    }
                }

                Section("Remote Screen (Server → This iPhone)") {
                    if vm.status.screen_sharing_requested {
                        Label("Server PC is requesting your iPhone screen", systemImage: "display")
                            .font(.caption)
                            .foregroundStyle(.cyan)
                    }
                    if vm.isScreenSharing {
                        Button("Stop Screen Share", role: .destructive) {
                            vm.stopScreenShare()
                        }
                        .buttonStyle(.bordered)
                    } else {
                        Button("Start Screen Share (ReplayKit)") {
                            vm.startScreenShare()
                        }
                        .buttonStyle(.borderedProminent)
                    }
                    if let hint = vm.remoteInputHint {
                        Text(hint)
                            .font(.caption2)
                            .foregroundStyle(.green)
                    }
                    Text("Streams live iPhone video to your Windows Server plus remote pointer overlay & clipboard text injection. Note: Apple's iOS sandbox restricts third-party apps from injecting OS-wide touches into other apps.")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }

                Section("Status") {
                    LabeledContent("Client Node", value: vm.status.client_connected ? "Connected" : "Offline")
                    LabeledContent("Controller", value: vm.status.controller_connected ? "Connected" : "Offline")
                    LabeledContent("Rust Core", value: vm.rustCoreLinked ? "Linked (QUIC + Relay)" : "Not Linked")
                    if let fp = vm.status.fingerprint {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("Verified Fingerprint").font(.caption).foregroundStyle(.secondary)
                            Text(fp).font(.caption2.monospaced()).foregroundStyle(.cyan)
                        }
                    }
                }
            }
            .navigationTitle("Remote Bridge")
        }
    }
}

private struct DevicesTabView: View {
    @ObservedObject var vm: BridgeViewModel
    let onOpenScreen: (String) -> Void
    let onOpenTerminal: (String) -> Void
    let onOpenFiles: (String) -> Void

    var body: some View {
        NavigationStack {
            Group {
                if !vm.status.controller_connected {
                    ContentUnavailableView(
                        "Controller Disconnected",
                        systemImage: "wifi.slash",
                        description: Text("Connect with Controller Mode enabled and your Server Auth Token.")
                    )
                } else if vm.clients.isEmpty {
                    ContentUnavailableView(
                        "No Connected Devices",
                        systemImage: "desktopcomputer",
                        description: Text("Pull to refresh or tap Reload once a PC client joins the server.")
                    )
                } else {
                    List(vm.clients) { client in
                        VStack(alignment: .leading, spacing: 8) {
                            HStack {
                                VStack(alignment: .leading) {
                                    Text(client.hostname).font(.headline)
                                    Text("\(client.os.uppercased()) • \(client.rtt_ms) ms")
                                        .font(.caption)
                                        .foregroundStyle(.cyan)
                                }
                                Spacer()
                                if let bat = client.telemetry?.battery_percent {
                                    Text("\(bat)%\(client.telemetry?.charging == true ? " ⚡" : "")")
                                        .font(.caption)
                                        .foregroundStyle(.green)
                                }
                            }

                            if let t = client.telemetry {
                                Text(
                                    String(
                                        format: "CPU %.0f%% • RAM %llu/%llu MB • Disk %llu/%llu GB free",
                                        t.cpu_percent, t.mem_used_mb, t.mem_total_mb, t.disk_free_gb, t.disk_total_gb
                                    )
                                )
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                            }

                            HStack(spacing: 8) {
                                Button("Screen") { onOpenScreen(client.id) }
                                    .buttonStyle(.borderedProminent)
                                    .controlSize(.small)
                                Button("Terminal") { onOpenTerminal(client.id) }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                                Button("Files") { onOpenFiles(client.id) }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                            }

                            HStack(spacing: 8) {
                                Button("Lock") { vm.sendPower(targetId: client.id, action: "lock") }
                                    .controlSize(.mini)
                                    .buttonStyle(.bordered)
                                Button("Wake") { vm.sendPower(targetId: client.id, action: "wake") }
                                    .controlSize(.mini)
                                    .buttonStyle(.bordered)
                                Button("Sleep") { vm.sendPower(targetId: client.id, action: "sleep") }
                                    .controlSize(.mini)
                                    .buttonStyle(.bordered)
                            }
                        }
                        .padding(.vertical, 4)
                    }
                    .refreshable { vm.refreshClients() }
                }
            }
            .navigationTitle("Devices (\(vm.clients.count))")
            .toolbar {
                ToolbarItem(placement: .automatic) {
                    Button {
                        vm.refreshClients()
                    } label: {
                        Image(systemName: "arrow.clockwise")
                    }
                    .disabled(!vm.status.controller_connected)
                }
            }
        }
    }
}

private struct RemoteDesktopTabView: View {
    @ObservedObject var vm: BridgeViewModel
    @State private var textInput: String = ""

    var body: some View {
        NavigationStack {
            VStack(spacing: 8) {
                HStack {
                    Picker("Quality", selection: Binding(
                        get: { vm.rdpQuality },
                        set: { vm.setRdpQuality($0) }
                    )) {
                        Text("Auto").tag("auto")
                        Text("High").tag("high")
                        Text("Bal").tag("balanced")
                        Text("Low").tag("low")
                    }
                    .pickerStyle(.segmented)

                    if vm.status.rdp_active {
                        Button("Stop", role: .destructive) { vm.closeRdp() }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                    }
                }
                .padding(.horizontal)

                GeometryReader { geo in
                    ZStack {
                        Color.black
                        #if canImport(UIKit)
                        if let data = vm.rdpJpegData, let uiImg = UIImage(data: data) {
                            Image(uiImage: uiImg)
                                .resizable()
                                .aspectRatio(contentMode: .fit)
                        } else {
                            Text(vm.status.rdp_active
                                ? "Waiting for remote video frames..."
                                : "Open Screen from the Devices tab.")
                                .foregroundStyle(.secondary)
                                .font(.callout)
                        }
                        #else
                        Text("Remote Desktop frame surface")
                            .foregroundStyle(.secondary)
                        #endif
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .contentShape(Rectangle())
                    .gesture(
                        SpatialTapGesture()
                            .onEnded { val in
                                guard geo.size.width > 0, geo.size.height > 0 else { return }
                                let x = Float(val.location.x / geo.size.width)
                                let y = Float(val.location.y / geo.size.height)
                                vm.rdpTap(xNorm: x, yNorm: y, rightClick: false)
                            }
                    )
                    .simultaneousGesture(
                        DragGesture(minimumDistance: 6)
                            .onChanged { val in
                                guard geo.size.width > 0, geo.size.height > 0 else { return }
                                let x = Float(val.location.x / geo.size.width)
                                let y = Float(val.location.y / geo.size.height)
                                vm.rdpMove(xNorm: x, yNorm: y)
                            }
                    )
                }
                .clipShape(RoundedRectangle(cornerRadius: 8))
                .padding(.horizontal)

                HStack(spacing: 8) {
                    TextField("Type text to send...", text: $textInput)
                        .textFieldStyle(.roundedBorder)
                    Button("Send") {
                        vm.rdpSendText(textInput)
                        textInput = ""
                    }
                    .buttonStyle(.borderedProminent)
                }
                .padding(.horizontal)

                HStack(spacing: 8) {
                    ForEach([("enter", "Enter"), ("backspace", "Bksp"), ("esc", "Esc"), ("tab", "Tab")], id: \.0) { pair in
                        Button(pair.1) { vm.rdpSpecialKey(pair.0) }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .frame(maxWidth: .infinity)
                    }
                }
                .padding([.horizontal, .bottom])
            }
            .navigationTitle("Remote Desktop")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
        }
    }
}

private struct TerminalTabView: View {
    @ObservedObject var vm: BridgeViewModel
    @State private var cmdInput: String = ""

    var body: some View {
        NavigationStack {
            VStack(spacing: 8) {
                ScrollViewReader { proxy in
                    ScrollView {
                        Text(vm.terminalText.isEmpty
                            ? "Select a device and open Terminal to run commands."
                            : vm.terminalText)
                            .font(.system(.caption, design: .monospaced))
                            .foregroundStyle(.green)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(10)
                            .id("term-end")
                    }
                    .background(Color(red: 0.03, green: 0.03, blue: 0.04))
                    .clipShape(RoundedRectangle(cornerRadius: 8))
                    .onChange(of: vm.terminalText.count) { _, _ in
                        proxy.scrollTo("term-end", anchor: .bottom)
                    }
                }

                HStack(spacing: 8) {
                    TextField("Command...", text: $cmdInput)
                        .textFieldStyle(.roundedBorder)
                        .autocorrectionDisabled()
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        #endif
                        .onSubmit {
                            vm.sendTerminalCommand(cmdInput)
                            cmdInput = ""
                        }
                    Button("Run") {
                        vm.sendTerminalCommand(cmdInput)
                        cmdInput = ""
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!vm.status.terminal_active || cmdInput.isEmpty)
                }
            }
            .padding()
            .navigationTitle("Terminal")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItemGroup(placement: .automatic) {
                    Button("Ctrl+C") { vm.interruptTerminal() }
                        .disabled(!vm.status.terminal_active)
                    Button("Close", role: .destructive) { vm.closeTerminal() }
                        .disabled(!vm.status.terminal_active)
                }
            }
        }
    }
}

private struct FilesTabView: View {
    @ObservedObject var vm: BridgeViewModel
    @State private var showUploader = false

    var body: some View {
        NavigationStack {
            VStack(spacing: 8) {
                HStack {
                    Text("/\(vm.currentRemotePath)")
                        .font(.caption.monospaced())
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer()
                    if !vm.currentRemotePath.isEmpty {
                        Button("Up") {
                            let parts = vm.currentRemotePath.split(separator: "/").dropLast()
                            vm.loadRemoteFiles(relPath: parts.joined(separator: "/"))
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                    }
                    Button("Upload") { showUploader = true }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                        .disabled(vm.selectedClientId == nil || !vm.status.controller_connected)
                }
                .padding(.horizontal)

                if let downloaded = vm.lastDownloadedFileURL {
                    HStack {
                        Text("Saved: \(downloaded.lastPathComponent)")
                            .font(.caption)
                            .foregroundStyle(.green)
                        Spacer()
                        ShareLink("Share", item: downloaded)
                            .font(.caption)
                    }
                    .padding(.horizontal)
                }

                if vm.selectedClientId == nil {
                    ContentUnavailableView(
                        "No Device Selected",
                        systemImage: "folder",
                        description: Text("Pick a connected PC in the Devices tab to browse its files.")
                    )
                } else {
                    List(vm.remoteFiles) { entry in
                        Button {
                            if entry.is_dir {
                                let next = vm.currentRemotePath.isEmpty
                                    ? entry.name
                                    : "\(vm.currentRemotePath)/\(entry.name)"
                                vm.loadRemoteFiles(relPath: next)
                            } else {
                                vm.downloadRemoteFile(entry)
                            }
                        } label: {
                            HStack {
                                Image(systemName: entry.is_dir ? "folder.fill" : "doc.fill")
                                    .foregroundStyle(entry.is_dir ? .cyan : .secondary)
                                VStack(alignment: .leading) {
                                    Text(entry.name).foregroundStyle(.primary)
                                    Text(entry.is_dir ? "Directory" : formatByteSize(entry.size))
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                if !entry.is_dir {
                                    Image(systemName: "arrow.down.circle")
                                        .foregroundStyle(.green)
                                }
                            }
                        }
                    }
                    .refreshable { vm.loadRemoteFiles() }
                }
            }
            .navigationTitle("Remote Files")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .fileImporter(
                isPresented: $showUploader,
                allowedContentTypes: [.item],
                allowsMultipleSelection: false
            ) { result in
                if case .success(let urls) = result, let first = urls.first {
                    vm.uploadLocalFile(url: first)
                }
            }
        }
    }
}
