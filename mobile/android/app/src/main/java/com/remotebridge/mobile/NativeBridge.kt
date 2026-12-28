package com.remotebridge.mobile

import org.json.JSONArray
import org.json.JSONObject

data class MobileStatus(
    val clientConnected: Boolean = false,
    val controllerConnected: Boolean = false,
    val awaitingApproval: Boolean = false,
    val connectionLost: Boolean = false,
    val target: String = "",
    val fingerprint: String? = null,
    val lastError: String? = null,
    val terminalActive: Boolean = false,
    val rdpActive: Boolean = false,
    val screenSharingRequested: Boolean = false,
    /** Null until the native engine has reported once. */
    val tailscaleActive: Boolean? = null,
)

sealed class IncomingRdpInput {
    data class MouseMove(val xNorm: Float, val yNorm: Float) : IncomingRdpInput()
    data class MouseDown(val button: Int) : IncomingRdpInput()
    data class MouseUp(val button: Int) : IncomingRdpInput()
    data class MouseScroll(val dx: Float, val dy: Float) : IncomingRdpInput()
    data class KeyChar(val ch: String) : IncomingRdpInput()
    data class SpecialKey(val key: String) : IncomingRdpInput()
    data class PasteText(val text: String) : IncomingRdpInput()
    data class Shortcut(val name: String) : IncomingRdpInput()
    data class Power(val action: String) : IncomingRdpInput()
}

data class TelemetryInfo(
    val cpuPercent: Float = 0f,
    val memUsedMb: Long = 0,
    val memTotalMb: Long = 0,
    val diskFreeGb: Long = 0,
    val diskTotalGb: Long = 0,
    val batteryPercent: Int? = null,
    val charging: Boolean? = null,
)

data class RemoteClient(
    val id: String,
    val hostname: String,
    val os: String,
    val rttMs: Long,
    val telemetry: TelemetryInfo?,
    val socksActive: Boolean,
    val clipboardActive: Boolean,
)

data class RemoteFileEntry(
    val name: String,
    val isDir: Boolean,
    val size: Long,
    val modifiedSecs: Long,
)

data class RemoteFileListing(
    val relPath: String,
    val entries: List<RemoteFileEntry>,
)

/**
 * Direct JNI binding into Rust `libmobile_core.so` (`mobile-core/src/jni_bridge.rs`).
 */
object NativeBridge {
    val isLoaded: Boolean
    val loadError: String?

    init {
        var loaded = false
        var err: String? = null
        try {
            System.loadLibrary("mobile_core")
            loaded = true
        } catch (t: Throwable) {
            err = "libmobile_core.so not bundled yet (${t.message}). Run build-rust.ps1 / build-rust.sh."
        }
        isLoaded = loaded
        loadError = err
    }

    external fun createEngine(dataDir: String, sharedDir: String, deviceName: String): Long
    external fun destroyEngine(handle: Long)
    external fun connect(
        handle: Long,
        target: String,
        token: String,
        fingerprint: String,
        trustNewCert: Boolean,
        enableClient: Boolean,
        enableController: Boolean,
    ): String

    external fun disconnect(handle: Long)
    external fun statusJson(handle: Long): String
    external fun updateTelemetry(
        handle: Long,
        cpuPercent: Float,
        memUsedMb: Long,
        memTotalMb: Long,
        diskFreeGb: Long,
        diskTotalGb: Long,
        batteryPercent: Int,
        charging: Int,
    )

    external fun pushLocalClipboard(handle: Long, text: String)
    external fun pollIncomingClipboard(handle: Long): String?
    external fun pushScreenFrame(handle: Long, width: Int, height: Int, jpegBytes: ByteArray)
    external fun pollIncomingRdpInputsJson(handle: Long): String?

    external fun listClientsJson(handle: Long): String
    external fun sendPower(handle: Long, targetId: String, action: String): String
    external fun listRemoteFilesJson(handle: Long, targetId: String, relPath: String): String
    external fun downloadRemoteFile(handle: Long, targetId: String, relPath: String, destPath: String): String
    external fun uploadRemoteFile(handle: Long, targetId: String, relDir: String, localPath: String): String

    external fun terminalOpen(handle: Long, targetId: String): String
    external fun terminalSend(handle: Long, command: String): String
    external fun terminalInterrupt(handle: Long): String
    external fun terminalPollOutput(handle: Long): String?
    external fun terminalClose(handle: Long)

    external fun rdpOpen(handle: Long, targetId: String): String
    external fun rdpPollJpeg(handle: Long): ByteArray?
    external fun rdpMouseMove(handle: Long, xNorm: Float, yNorm: Float)
    external fun rdpMouseButton(handle: Long, button: Int, down: Boolean)
    external fun rdpScroll(handle: Long, dx: Float, dy: Float)
    external fun rdpSendText(handle: Long, text: String)
    external fun rdpSpecialKey(handle: Long, keyName: String)
    external fun rdpSetQuality(handle: Long, quality: String)
    external fun rdpClose(handle: Long)

    fun parseEnvelope(raw: String): Result<Any?> {
        return try {
            val obj = JSONObject(raw)
            if (obj.optBoolean("ok", false)) {
                Result.success(obj.opt("data"))
            } else {
                Result.failure(IllegalStateException(obj.optString("error", "Unknown native error")))
            }
        } catch (e: Exception) {
            Result.failure(e)
        }
    }

    fun parseStatus(raw: String): MobileStatus {
        val data = parseEnvelope(raw).getOrNull() as? JSONObject ?: return MobileStatus()
        return MobileStatus(
            clientConnected = data.optBoolean("client_connected", false),
            controllerConnected = data.optBoolean("controller_connected", false),
            awaitingApproval = data.optBoolean("awaiting_approval", false),
            connectionLost = data.optBoolean("connection_lost", false),
            target = data.optString("target", ""),
            fingerprint = data.optString("fingerprint").takeIf { it.isNotEmpty() && !data.isNull("fingerprint") },
            lastError = data.optString("last_error").takeIf { it.isNotEmpty() && !data.isNull("last_error") },
            terminalActive = data.optBoolean("terminal_active", false),
            rdpActive = data.optBoolean("rdp_active", false),
            screenSharingRequested = data.optBoolean("screen_sharing_requested", false),
            tailscaleActive = data.optBoolean("tailscale_active", false),
        )
    }

    fun parseIncomingRdpInputs(raw: String): List<IncomingRdpInput> {
        val arr = parseEnvelope(raw).getOrNull() as? JSONArray ?: return emptyList()
        val out = mutableListOf<IncomingRdpInput>()
        for (i in 0 until arr.length()) {
            val o = arr.optJSONObject(i) ?: continue
            when (o.optString("kind")) {
                "MouseMove" -> out += IncomingRdpInput.MouseMove(
                    o.optDouble("x_norm", 0.5).toFloat(),
                    o.optDouble("y_norm", 0.5).toFloat(),
                )
                "MouseDown" -> out += IncomingRdpInput.MouseDown(o.optInt("button", 0))
                "MouseUp" -> out += IncomingRdpInput.MouseUp(o.optInt("button", 0))
                "MouseScroll" -> out += IncomingRdpInput.MouseScroll(
                    o.optDouble("dx", 0.0).toFloat(),
                    o.optDouble("dy", 0.0).toFloat(),
                )
                "KeyChar" -> out += IncomingRdpInput.KeyChar(o.optString("ch", ""))
                "SpecialKey" -> out += IncomingRdpInput.SpecialKey(o.optString("key", ""))
                "PasteText" -> out += IncomingRdpInput.PasteText(o.optString("text", ""))
                "Shortcut" -> out += IncomingRdpInput.Shortcut(o.optString("name", ""))
                "Power" -> out += IncomingRdpInput.Power(o.optString("action", ""))
            }
        }
        return out
    }

    fun parseClients(raw: String): Result<List<RemoteClient>> {
        val env = parseEnvelope(raw)
        if (env.isFailure) return Result.failure(env.exceptionOrNull()!!)
        val arr = env.getOrNull() as? JSONArray ?: return Result.success(emptyList())
        val out = mutableListOf<RemoteClient>()
        for (i in 0 until arr.length()) {
            val o = arr.optJSONObject(i) ?: continue
            val tObj = o.optJSONObject("telemetry")
            val telemetry = tObj?.let {
                TelemetryInfo(
                    cpuPercent = it.optDouble("cpu_percent", 0.0).toFloat(),
                    memUsedMb = it.optLong("mem_used_mb", 0),
                    memTotalMb = it.optLong("mem_total_mb", 0),
                    diskFreeGb = it.optLong("disk_free_gb", 0),
                    diskTotalGb = it.optLong("disk_total_gb", 0),
                    batteryPercent = if (it.isNull("battery_percent")) null else it.optInt("battery_percent"),
                    charging = if (it.isNull("charging")) null else it.optBoolean("charging"),
                )
            }
            out += RemoteClient(
                id = o.optString("id"),
                hostname = o.optString("hostname", "Unknown"),
                os = o.optString("os", "unknown"),
                rttMs = o.optLong("rtt_ms", 0),
                telemetry = telemetry,
                socksActive = o.optBoolean("socks_active", false),
                clipboardActive = o.optBoolean("clipboard_active", false),
            )
        }
        return Result.success(out)
    }

    fun parseFileList(raw: String): Result<RemoteFileListing> {
        val env = parseEnvelope(raw)
        if (env.isFailure) return Result.failure(env.exceptionOrNull()!!)
        val data = env.getOrNull() as? JSONObject
            ?: return Result.failure(IllegalStateException("Malformed file list response"))
        if (data.has("Err")) {
            return Result.failure(IllegalStateException(data.optString("Err", "Remote file error")))
        }
        val okObj = data.optJSONObject("Ok")
            ?: return Result.failure(IllegalStateException("Missing Ok payload in file list"))
        val relPath = okObj.optString("rel_path", "")
        val arr = okObj.optJSONArray("entries") ?: JSONArray()
        val entries = mutableListOf<RemoteFileEntry>()
        for (i in 0 until arr.length()) {
            val e = arr.optJSONObject(i) ?: continue
            entries += RemoteFileEntry(
                name = e.optString("name"),
                isDir = e.optBoolean("is_dir", false),
                size = e.optLong("size", 0),
                modifiedSecs = e.optLong("modified_secs", 0),
            )
        }
        return Result.success(RemoteFileListing(relPath, entries))
    }
}
