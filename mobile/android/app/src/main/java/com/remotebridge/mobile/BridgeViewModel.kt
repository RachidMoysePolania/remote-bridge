package com.remotebridge.mobile

import android.app.ActivityManager
import android.app.Application
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.BatteryManager
import android.os.Build
import android.os.Environment
import android.os.StatFs
import android.provider.OpenableColumns
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

class BridgeViewModel(application: Application) : AndroidViewModel(application) {
    private val appCtx: Context = application.applicationContext
    private var engineHandle: Long = 0L

    // Connection form state
    private val connectionStore = ConnectionStore(appCtx)
    var connectionMethod by mutableStateOf(connectionStore.method())
    private var addresses by mutableStateOf(connectionStore.addresses())
    var addressInput: String
        get() = addresses[connectionMethod].orEmpty()
        set(value) {
            addresses = addresses + (connectionMethod to value)
        }
    var tokenInput by mutableStateOf("")
    var fingerprintInput by mutableStateOf("")
    var trustNewCert by mutableStateOf(false)
    var enableClientMode by mutableStateOf(true)
    var enableControllerMode by mutableStateOf(true)

    // Live runtime state
    var status by mutableStateOf(MobileStatus())
    var bannerMessage by mutableStateOf<String?>(NativeBridge.loadError)
    var isBusy by mutableStateOf(false)
    var isScreenSharing by mutableStateOf(ScreenCaptureService.isCapturing)
    var isAccessibilityEnabled by mutableStateOf(RemoteControlAccessibilityService.isEnabled)

    // Controller state
    var clients by mutableStateOf<List<RemoteClient>>(emptyList())
    var selectedClientId by mutableStateOf<String?>(null)

    // Remote Desktop state
    var rdpBitmap by mutableStateOf<Bitmap?>(null)
    var rdpQuality by mutableStateOf("auto")

    // Remote Terminal state
    var terminalText by mutableStateOf("")

    // Remote Files state
    var currentRemotePath by mutableStateOf("")
    var remoteFiles by mutableStateOf<List<RemoteFileEntry>>(emptyList())

    // Shared folder exposed when Mobile Client Mode is active
    val sharedDir: File = File(
        appCtx.getExternalFilesDir(Environment.DIRECTORY_DOCUMENTS) ?: appCtx.filesDir,
        "RemoteBridgeShared"
    ).apply { mkdirs() }

    private val downloadsDir: File = File(
        appCtx.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: appCtx.filesDir,
        "RemoteBridgeDownloads"
    ).apply { mkdirs() }

    private var lastLocalClipboard: String = ""

    init {
        if (NativeBridge.isLoaded) {
            val dataDir = File(appCtx.filesDir, "rb_data").apply { mkdirs() }
            val deviceName = "${Build.MANUFACTURER} ${Build.MODEL}".trim().ifEmpty { "Android" }
            engineHandle = NativeBridge.createEngine(
                dataDir.absolutePath,
                sharedDir.absolutePath,
                deviceName,
            )
            ScreenCaptureService.onFrameCaptured = { w, h, jpeg ->
                val handle = engineHandle
                if (handle != 0L) {
                    NativeBridge.pushScreenFrame(handle, w, h, jpeg)
                }
            }
            ScreenCaptureService.onCaptureStateChanged = { active ->
                viewModelScope.launch(Dispatchers.Main) {
                    isScreenSharing = active
                }
            }
            startPollingLoops()
        }
    }

    private fun startPollingLoops() {
        // Status + clipboard + telemetry loop
        viewModelScope.launch(Dispatchers.IO) {
            var tick = 0
            while (isActive && engineHandle != 0L) {
                val st = NativeBridge.parseStatus(NativeBridge.statusJson(engineHandle))
                val accEnabled = RemoteControlAccessibilityService.isEnabled
                val capActive = ScreenCaptureService.isCapturing
                withContext(Dispatchers.Main) {
                    if (isBusy && st.awaitingApproval) {
                        bannerMessage = "Waiting for approval on the server. Approve this device there, or cancel and check the token."
                    } else if (st.connectionLost && !status.connectionLost) {
                        bannerMessage = "Lost the connection to the server. Tap Connect to try again."
                    }
                    status = st
                    isAccessibilityEnabled = accEnabled
                    isScreenSharing = capActive
                }

                // Feed phone telemetry every 3s while Client Mode is connected
                if (st.clientConnected && tick % 6 == 0) {
                    pushDeviceTelemetry()
                }

                // Bidirectional clipboard sync
                if (st.clientConnected) {
                    NativeBridge.pollIncomingClipboard(engineHandle)?.let { incoming ->
                        if (incoming != lastLocalClipboard) {
                            lastLocalClipboard = incoming
                            withContext(Dispatchers.Main) {
                                setAndroidClipboard(incoming)
                            }
                        }
                    }
                    if (tick % 4 == 0) {
                        val currentClip = withContext(Dispatchers.Main) { readAndroidClipboard() }
                        if (!currentClip.isNullOrEmpty() && currentClip != lastLocalClipboard) {
                            lastLocalClipboard = currentClip
                            NativeBridge.pushLocalClipboard(engineHandle, currentClip)
                        }
                    }
                }

                // Terminal output drain
                if (st.terminalActive) {
                    NativeBridge.terminalPollOutput(engineHandle)?.let { chunk ->
                        if (chunk.isNotEmpty()) {
                            withContext(Dispatchers.Main) {
                                val combined = terminalText + chunk
                                terminalText = if (combined.length > 40_000) {
                                    combined.takeLast(40_000)
                                } else {
                                    combined
                                }
                            }
                        }
                    }
                }

                tick++
                delay(500)
            }
        }

        // High-frequency incoming remote control input dispatcher (Server PC -> This Phone)
        viewModelScope.launch(Dispatchers.IO) {
            while (isActive && engineHandle != 0L) {
                if (status.clientConnected) {
                    val rawInputs = NativeBridge.pollIncomingRdpInputsJson(engineHandle)
                    if (!rawInputs.isNullOrEmpty()) {
                        val events = NativeBridge.parseIncomingRdpInputs(rawInputs)
                        if (events.isNotEmpty()) {
                            withContext(Dispatchers.Main) {
                                val svc = RemoteControlAccessibilityService.instance
                                for (ev in events) {
                                    svc?.handleInput(ev)
                                }
                            }
                        }
                    }
                    delay(25)
                } else {
                    delay(250)
                }
            }
        }

        // High-frequency RDP JPEG frame polling (~30 fps when active)
        viewModelScope.launch(Dispatchers.IO) {
            while (isActive && engineHandle != 0L) {
                if (status.rdpActive) {
                    val jpeg = NativeBridge.rdpPollJpeg(engineHandle)
                    if (jpeg != null && jpeg.isNotEmpty()) {
                        val bmp = BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size)
                        if (bmp != null) {
                            withContext(Dispatchers.Main) {
                                rdpBitmap = bmp
                            }
                        }
                    }
                    delay(33)
                } else {
                    delay(250)
                }
            }
        }
    }

    private fun pushDeviceTelemetry() {
        val am = appCtx.getSystemService(Context.ACTIVITY_SERVICE) as? ActivityManager
        val memInfo = ActivityManager.MemoryInfo()
        am?.getMemoryInfo(memInfo)
        val totalMb = memInfo.totalMem / (1024 * 1024)
        val availMb = memInfo.availMem / (1024 * 1024)
        val usedMb = (totalMb - availMb).coerceAtLeast(0)

        val stat = StatFs(Environment.getDataDirectory().path)
        val diskFreeGb = stat.availableBytes / (1024L * 1024L * 1024L)
        val diskTotalGb = stat.totalBytes / (1024L * 1024L * 1024L)

        val batteryIntent = appCtx.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        val level = batteryIntent?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
        val scale = batteryIntent?.getIntExtra(BatteryManager.EXTRA_SCALE, -1) ?: -1
        val batteryPct = if (level >= 0 && scale > 0) (level * 100 / scale) else -1
        val bStatus = batteryIntent?.getIntExtra(BatteryManager.EXTRA_STATUS, -1) ?: -1
        val charging = when (bStatus) {
            BatteryManager.BATTERY_STATUS_CHARGING, BatteryManager.BATTERY_STATUS_FULL -> 1
            BatteryManager.BATTERY_STATUS_DISCHARGING, BatteryManager.BATTERY_STATUS_NOT_CHARGING -> 0
            else -> -1
        }

        NativeBridge.updateTelemetry(
            handle = engineHandle,
            cpuPercent = 0f,
            memUsedMb = usedMb,
            memTotalMb = totalMb,
            diskFreeGb = diskFreeGb,
            diskTotalGb = diskTotalGb,
            batteryPercent = batteryPct,
            charging = charging,
        )
    }

    private fun readAndroidClipboard(): String? {
        val cm = appCtx.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return null
        val clip = cm.primaryClip ?: return null
        if (clip.itemCount == 0) return null
        return clip.getItemAt(0).coerceToText(appCtx)?.toString()
    }

    private fun setAndroidClipboard(text: String) {
        val cm = appCtx.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
        cm.setPrimaryClip(ClipData.newPlainText("Remote Bridge", text))
    }

    fun connect() {
        if (engineHandle == 0L) {
            bannerMessage = NativeBridge.loadError ?: "Native engine unavailable"
            return
        }
        val target = connectionMethod.target(addressInput)
        if (target == null) {
            bannerMessage = "Enter the server's public URL first"
            return
        }
        connectionStore.save(connectionMethod, addresses)
        viewModelScope.launch(Dispatchers.IO) {
            withContext(Dispatchers.Main) {
                isBusy = true
                bannerMessage = if (target == "auto") {
                    "Searching for the server on this network..."
                } else {
                    "Connecting to $target..."
                }
            }
            val raw = NativeBridge.connect(
                handle = engineHandle,
                target = target,
                token = tokenInput.trim(),
                fingerprint = fingerprintInput.trim(),
                trustNewCert = trustNewCert,
                enableClient = enableClientMode,
                enableController = enableControllerMode,
            )
            val parsed = NativeBridge.parseEnvelope(raw)
            withContext(Dispatchers.Main) {
                isBusy = false
                bannerMessage = parsed.fold(
                    onSuccess = { it?.toString() ?: "Connected" },
                    onFailure = { "Error: ${it.message}" },
                )
            }
            if (parsed.isSuccess && enableControllerMode) {
                refreshClients()
            }
        }
    }

    fun disconnect() {
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.disconnect(engineHandle)
            withContext(Dispatchers.Main) {
                clients = emptyList()
                selectedClientId = null
                rdpBitmap = null
                remoteFiles = emptyList()
                bannerMessage = "Disconnected"
            }
        }
    }

    fun refreshClients() {
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeBridge.parseClients(NativeBridge.listClientsJson(engineHandle))
            withContext(Dispatchers.Main) {
                res.fold(
                    onSuccess = { list ->
                        clients = list
                        if (selectedClientId == null && list.isNotEmpty()) {
                            selectedClientId = list.first().id
                        }
                    },
                    onFailure = { bannerMessage = "List devices failed: ${it.message}" },
                )
            }
        }
    }

    fun selectClient(id: String) {
        selectedClientId = id
        currentRemotePath = ""
        remoteFiles = emptyList()
    }

    fun sendPower(targetId: String, action: String) {
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeBridge.parseEnvelope(NativeBridge.sendPower(engineHandle, targetId, action))
            withContext(Dispatchers.Main) {
                bannerMessage = res.fold(
                    onSuccess = { it?.toString() ?: "Power command sent" },
                    onFailure = { "Power failed: ${it.message}" },
                )
            }
        }
    }

    fun openRdp(targetId: String) {
        if (engineHandle == 0L) return
        selectedClientId = targetId
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeBridge.parseEnvelope(NativeBridge.rdpOpen(engineHandle, targetId))
            withContext(Dispatchers.Main) {
                bannerMessage = res.fold(
                    onSuccess = { "Remote Desktop started" },
                    onFailure = { "RDP failed: ${it.message}" },
                )
            }
        }
    }

    fun closeRdp() {
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.rdpClose(engineHandle)
            withContext(Dispatchers.Main) { rdpBitmap = null }
        }
    }

    fun rdpTap(xNorm: Float, yNorm: Float, rightClick: Boolean = false) {
        if (engineHandle == 0L) return
        val btn = if (rightClick) 1 else 0
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.rdpMouseMove(engineHandle, xNorm, yNorm)
            NativeBridge.rdpMouseButton(engineHandle, btn, true)
            delay(35)
            NativeBridge.rdpMouseButton(engineHandle, btn, false)
        }
    }

    fun rdpMove(xNorm: Float, yNorm: Float) {
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.rdpMouseMove(engineHandle, xNorm, yNorm)
        }
    }

    fun rdpScroll(dx: Float, dy: Float) {
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.rdpScroll(engineHandle, dx, dy)
        }
    }

    fun rdpSendText(text: String) {
        if (engineHandle == 0L || text.isEmpty()) return
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.rdpSendText(engineHandle, text)
        }
    }

    fun rdpSpecialKey(keyName: String) {
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.rdpSpecialKey(engineHandle, keyName)
        }
    }

    fun setRdpQualityMode(quality: String) {
        rdpQuality = quality
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.rdpSetQuality(engineHandle, quality)
        }
    }

    fun openTerminal(targetId: String) {
        if (engineHandle == 0L) return
        selectedClientId = targetId
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeBridge.parseEnvelope(NativeBridge.terminalOpen(engineHandle, targetId))
            withContext(Dispatchers.Main) {
                terminalText = ""
                bannerMessage = res.fold(
                    onSuccess = { "Terminal session opened" },
                    onFailure = { "Terminal failed: ${it.message}" },
                )
            }
        }
    }

    fun sendTerminalCommand(cmd: String) {
        if (engineHandle == 0L || cmd.isBlank()) return
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeBridge.parseEnvelope(NativeBridge.terminalSend(engineHandle, cmd))
            if (res.isFailure) {
                withContext(Dispatchers.Main) {
                    bannerMessage = "Terminal error: ${res.exceptionOrNull()?.message}"
                }
            }
        }
    }

    fun interruptTerminal() {
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.terminalInterrupt(engineHandle)
        }
    }

    fun closeTerminal() {
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            NativeBridge.terminalClose(engineHandle)
        }
    }

    fun loadRemoteFiles(relPath: String = currentRemotePath) {
        val targetId = selectedClientId ?: return
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            val res = NativeBridge.parseFileList(
                NativeBridge.listRemoteFilesJson(engineHandle, targetId, relPath)
            )
            withContext(Dispatchers.Main) {
                res.fold(
                    onSuccess = { listing ->
                        currentRemotePath = listing.relPath
                        remoteFiles = listing.entries
                    },
                    onFailure = { bannerMessage = "Files failed: ${it.message}" },
                )
            }
        }
    }

    fun downloadRemoteFile(entry: RemoteFileEntry) {
        val targetId = selectedClientId ?: return
        if (engineHandle == 0L) return
        val rel = if (currentRemotePath.isEmpty()) entry.name else "$currentRemotePath/${entry.name}"
        val dest = File(downloadsDir, entry.name)
        viewModelScope.launch(Dispatchers.IO) {
            withContext(Dispatchers.Main) { bannerMessage = "Downloading ${entry.name}..." }
            val res = NativeBridge.parseEnvelope(
                NativeBridge.downloadRemoteFile(engineHandle, targetId, rel, dest.absolutePath)
            )
            withContext(Dispatchers.Main) {
                bannerMessage = res.fold(
                    onSuccess = { "Saved ${entry.name} ($it bytes) to ${dest.name}" },
                    onFailure = { "Download failed: ${it.message}" },
                )
            }
        }
    }

    fun uploadUriToRemote(uri: Uri) {
        val targetId = selectedClientId ?: return
        if (engineHandle == 0L) return
        viewModelScope.launch(Dispatchers.IO) {
            val fileName = resolveFileName(uri) ?: "upload_${System.currentTimeMillis()}.bin"
            val tempFile = File(appCtx.cacheDir, fileName)
            try {
                appCtx.contentResolver.openInputStream(uri)?.use { input ->
                    tempFile.outputStream().use { output -> input.copyTo(output) }
                } ?: throw IllegalStateException("Unable to open selected file")

                withContext(Dispatchers.Main) { bannerMessage = "Uploading $fileName..." }
                val res = NativeBridge.parseEnvelope(
                    NativeBridge.uploadRemoteFile(engineHandle, targetId, currentRemotePath, tempFile.absolutePath)
                )
                withContext(Dispatchers.Main) {
                    bannerMessage = res.fold(
                        onSuccess = { it?.toString() ?: "Uploaded $fileName" },
                        onFailure = { "Upload failed: ${it.message}" },
                    )
                }
                if (res.isSuccess) loadRemoteFiles(currentRemotePath)
            } catch (e: Exception) {
                withContext(Dispatchers.Main) { bannerMessage = "Upload failed: ${e.message}" }
            } finally {
                tempFile.delete()
            }
        }
    }

    private fun resolveFileName(uri: Uri): String? {
        appCtx.contentResolver.query(uri, null, null, null, null)?.use { cursor ->
            val idx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
            if (idx >= 0 && cursor.moveToFirst()) {
                return cursor.getString(idx)
            }
        }
        return uri.lastPathSegment?.substringAfterLast('/')
    }

    fun startScreenShare(resultCode: Int, data: Intent) {
        val intent = Intent(appCtx, ScreenCaptureService::class.java).apply {
            putExtra(ScreenCaptureService.EXTRA_RESULT_CODE, resultCode)
            putExtra(ScreenCaptureService.EXTRA_RESULT_DATA, data)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            appCtx.startForegroundService(intent)
        } else {
            appCtx.startService(intent)
        }
        bannerMessage = "Screen sharing started — your Server PC can now view this phone"
    }

    fun stopScreenShare() {
        val intent = Intent(appCtx, ScreenCaptureService::class.java).apply {
            action = ScreenCaptureService.ACTION_STOP
        }
        appCtx.startService(intent)
        isScreenSharing = false
        bannerMessage = "Screen sharing stopped"
    }

    override fun onCleared() {
        super.onCleared()
        ScreenCaptureService.onFrameCaptured = null
        ScreenCaptureService.onCaptureStateChanged = null
        if (engineHandle != 0L) {
            NativeBridge.destroyEngine(engineHandle)
            engineHandle = 0L
        }
    }
}
