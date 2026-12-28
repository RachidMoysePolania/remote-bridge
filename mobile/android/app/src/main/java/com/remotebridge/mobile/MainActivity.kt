package com.remotebridge.mobile

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Bundle
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.viewmodel.compose.viewModel

private val DarkPalette = darkColorScheme(
    primary = Color(0xFF38BDF8),
    secondary = Color(0xFF22C55E),
    background = Color(0xFF09090B),
    surface = Color(0xFF18181B),
    surfaceVariant = Color(0xFF27272A),
    onBackground = Color(0xFFF4F4F5),
    onSurface = Color(0xFFF4F4F5),
)

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            MaterialTheme(colorScheme = DarkPalette) {
                Surface(modifier = Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
                    RemoteBridgeMobileRoot()
                }
            }
        }
    }
}

private enum class MobileTab(val label: String) {
    Connect("Connect"),
    Devices("Devices"),
    Screen("Screen"),
    Terminal("Terminal"),
    Files("Files"),
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun RemoteBridgeMobileRoot(vm: BridgeViewModel = viewModel()) {
    var activeTab by remember { mutableStateOf(MobileTab.Connect) }

    Scaffold(
        topBar = {
            TopAppBar(
                title = {
                    Column {
                        Text("Remote Bridge", fontWeight = FontWeight.Bold, fontSize = 18.sp)
                        val subtitle = when {
                            vm.status.clientConnected && vm.status.controllerConnected ->
                                "Client + Controller connected"
                            vm.status.controllerConnected -> "Controller connected"
                            vm.status.clientConnected -> "Client node connected"
                            else -> "Disconnected"
                        }
                        Text(
                            subtitle,
                            fontSize = 12.sp,
                            color = if (vm.status.clientConnected || vm.status.controllerConnected)
                                Color(0xFF22C55E) else Color(0xFFA1A1AA),
                        )
                    }
                },
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.surface,
                ),
            )
        },
        bottomBar = {
            NavigationBar(containerColor = MaterialTheme.colorScheme.surface) {
                MobileTab.entries.forEach { tab ->
                    val icon = when (tab) {
                        MobileTab.Connect -> Icons.Default.Link
                        MobileTab.Devices -> Icons.Default.Devices
                        MobileTab.Screen -> Icons.Default.DesktopWindows
                        MobileTab.Terminal -> Icons.Default.Terminal
                        MobileTab.Files -> Icons.Default.Folder
                    }
                    NavigationBarItem(
                        selected = activeTab == tab,
                        onClick = {
                            activeTab = tab
                            if (tab == MobileTab.Devices && vm.status.controllerConnected) {
                                vm.refreshClients()
                            } else if (tab == MobileTab.Files && vm.selectedClientId != null) {
                                vm.loadRemoteFiles()
                            }
                        },
                        icon = { Icon(icon, contentDescription = tab.label) },
                        label = { Text(tab.label, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                    )
                }
            }
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .padding(padding)
                .fillMaxSize()
        ) {
            vm.bannerMessage?.let { msg ->
                Surface(
                    color = MaterialTheme.colorScheme.surfaceVariant,
                    modifier = Modifier.fillMaxWidth()
                ) {
                    Text(
                        text = msg,
                        fontSize = 12.sp,
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                        maxLines = 6,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }

            when (activeTab) {
                MobileTab.Connect -> ConnectScreen(vm)
                MobileTab.Devices -> DevicesScreen(
                    vm = vm,
                    onOpenScreen = { id ->
                        vm.openRdp(id)
                        activeTab = MobileTab.Screen
                    },
                    onOpenTerminal = { id ->
                        vm.openTerminal(id)
                        activeTab = MobileTab.Terminal
                    },
                    onOpenFiles = { id ->
                        vm.selectClient(id)
                        vm.loadRemoteFiles("")
                        activeTab = MobileTab.Files
                    },
                )
                MobileTab.Screen -> RemoteDesktopScreen(vm)
                MobileTab.Terminal -> TerminalScreen(vm)
                MobileTab.Files -> FilesScreen(vm)
            }
        }
    }
}

private const val TAILSCALE_PACKAGE = "com.tailscale.ipn"

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ConnectionMethodPicker(vm: BridgeViewModel) {
    SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
        ConnectionMethod.entries.forEachIndexed { index, method ->
            SegmentedButton(
                selected = vm.connectionMethod == method,
                onClick = { vm.connectionMethod = method },
                shape = SegmentedButtonDefaults.itemShape(index, ConnectionMethod.entries.size),
                label = { Text(method.label, maxLines = 1) },
            )
        }
    }
}

@Composable
private fun TailscaleOffCard() {
    val context = LocalContext.current
    val launchIntent = context.packageManager.getLaunchIntentForPackage(TAILSCALE_PACKAGE)
    Card(colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceVariant)) {
        Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text("Tailscale is off on this phone", fontWeight = FontWeight.SemiBold, fontSize = 14.sp)
            Text(
                if (launchIntent != null) {
                    "Open Tailscale and turn it on, using the same account as the server. A server you " +
                        "already paired is still found on this Wi-Fi."
                } else {
                    "Install Tailscale and sign in with the same account as the server. Without it, use " +
                        "Local on the same Wi-Fi, or a public URL."
                },
                fontSize = 12.sp,
                color = Color(0xFFA1A1AA),
            )
            Button(onClick = {
                val store = Uri.parse("https://play.google.com/store/apps/details?id=$TAILSCALE_PACKAGE")
                runCatching {
                    context.startActivity(launchIntent ?: Intent(Intent.ACTION_VIEW, store))
                }
            }) {
                Text(if (launchIntent != null) "Open Tailscale" else "Get Tailscale")
            }
        }
    }
}

@Composable
private fun ConnectScreen(vm: BridgeViewModel) {
    val context = LocalContext.current
    val projectionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        val data = result.data
        if (result.resultCode == Activity.RESULT_OK && data != null) {
            vm.startScreenShare(result.resultCode, data)
        } else {
            vm.bannerMessage = "Screen share permission was cancelled"
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text("Server Connection", fontWeight = FontWeight.SemiBold, fontSize = 16.sp)
        ConnectionMethodPicker(vm)

        if (vm.connectionMethod == ConnectionMethod.Tailscale && vm.status.tailscaleActive == false) {
            TailscaleOffCard()
        }

        OutlinedTextField(
            value = vm.addressInput,
            onValueChange = { vm.addressInput = it },
            label = { Text(vm.connectionMethod.fieldLabel) },
            supportingText = { Text(vm.connectionMethod.help) },
            singleLine = true,
            keyboardOptions = KeyboardOptions(
                keyboardType = KeyboardType.Uri,
                autoCorrectEnabled = false,
            ),
            modifier = Modifier.fillMaxWidth(),
        )

        OutlinedTextField(
            value = vm.tokenInput,
            onValueChange = { vm.tokenInput = it },
            label = { Text("Auth Token (required for Controller Mode)") },
            supportingText = { Text("Not saved on this phone. Enter it again after restarting the app.") },
            singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )

        OutlinedTextField(
            value = vm.fingerprintInput,
            onValueChange = { vm.fingerprintInput = it },
            label = { Text("SHA-256 Cert Fingerprint (optional TOFU pin)") },
            singleLine = true,
            modifier = Modifier.fillMaxWidth(),
        )

        Card(colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface)) {
            Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("Mobile Client Mode", fontWeight = FontWeight.Medium)
                        Text(
                            "Expose phone shared folder, clipboard & battery/RAM telemetry to Server PC",
                            fontSize = 11.sp,
                            color = Color(0xFFA1A1AA),
                        )
                    }
                    Switch(checked = vm.enableClientMode, onCheckedChange = { vm.enableClientMode = it })
                }

                HorizontalDivider(color = MaterialTheme.colorScheme.surfaceVariant)

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("Mobile Controller Mode", fontWeight = FontWeight.Medium)
                        Text(
                            "Control connected PCs: Remote Desktop, Terminal, Files & Power",
                            fontSize = 11.sp,
                            color = Color(0xFFA1A1AA),
                        )
                    }
                    Switch(checked = vm.enableControllerMode, onCheckedChange = { vm.enableControllerMode = it })
                }

                HorizontalDivider(color = MaterialTheme.colorScheme.surfaceVariant)

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text("Trust new or changed certificate", fontSize = 13.sp)
                    Checkbox(checked = vm.trustNewCert, onCheckedChange = { vm.trustNewCert = it })
                }
            }
        }

        Row(horizontalArrangement = Arrangement.spacedBy(12.dp), modifier = Modifier.fillMaxWidth()) {
            Button(
                onClick = { vm.connect() },
                enabled = !vm.isBusy && (vm.enableClientMode || vm.enableControllerMode),
                modifier = Modifier.weight(1f),
            ) {
                Text(if (vm.isBusy) "Connecting..." else "Connect")
            }
            OutlinedButton(
                onClick = { vm.disconnect() },
                enabled = vm.status.clientConnected || vm.status.controllerConnected ||
                    vm.status.awaitingApproval,
                modifier = Modifier.weight(1f),
            ) {
                Text(if (vm.status.awaitingApproval) "Cancel" else "Disconnect")
            }
        }

        vm.status.fingerprint?.let { fp ->
            Card(colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface)) {
                Column(modifier = Modifier.padding(12.dp)) {
                    Text("Verified Server Fingerprint", fontWeight = FontWeight.Medium, fontSize = 12.sp)
                    Text(fp, fontFamily = FontFamily.Monospace, fontSize = 11.sp, color = Color(0xFF38BDF8))
                }
            }
        }

        // Server -> Phone Remote Desktop & Touch Control setup card
        Card(colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface)) {
            Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text("Remote Control (Server → This Phone)", fontWeight = FontWeight.SemiBold, fontSize = 14.sp)
                    if (vm.status.screenSharingRequested) {
                        Text("SERVER VIEWING", fontSize = 10.sp, fontWeight = FontWeight.Bold, color = Color(0xFF38BDF8))
                    }
                }
                Text(
                    "Enable Screen Share to stream your Android display to your Windows Server, and enable Accessibility to allow mouse clicks, swipes, Back/Home, and typing from the Server.",
                    fontSize = 11.sp,
                    color = Color(0xFFA1A1AA),
                )

                Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.fillMaxWidth()) {
                    if (vm.isScreenSharing) {
                        OutlinedButton(
                            onClick = { vm.stopScreenShare() },
                            modifier = Modifier.weight(1f),
                        ) {
                            Text("Stop Screen Share", fontSize = 12.sp, color = Color(0xFFEF4444))
                        }
                    } else {
                        Button(
                            onClick = {
                                val mpm = context.getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
                                projectionLauncher.launch(mpm.createScreenCaptureIntent())
                            },
                            modifier = Modifier.weight(1f),
                        ) {
                            Text("Start Screen Share", fontSize = 12.sp)
                        }
                    }

                    FilledTonalButton(
                        onClick = {
                            context.startActivity(
                                Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                            )
                        },
                        modifier = Modifier.weight(1f),
                    ) {
                        Text(
                            if (vm.isAccessibilityEnabled) "Touch Control: ON" else "Enable Touch Control",
                            fontSize = 12.sp,
                            color = if (vm.isAccessibilityEnabled) Color(0xFF22C55E) else Color(0xFFFBBF24),
                        )
                    }
                }
            }
        }

        Text(
            "Shared Phone Folder: ${vm.sharedDir.absolutePath}",
            fontSize = 11.sp,
            color = Color(0xFFA1A1AA),
        )
    }
}

@Composable
private fun DevicesScreen(
    vm: BridgeViewModel,
    onOpenScreen: (String) -> Unit,
    onOpenTerminal: (String) -> Unit,
    onOpenFiles: (String) -> Unit,
) {
    Column(modifier = Modifier.fillMaxSize().padding(12.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text("Connected Devices (${vm.clients.size})", fontWeight = FontWeight.SemiBold, fontSize = 16.sp)
            TextButton(onClick = { vm.refreshClients() }, enabled = vm.status.controllerConnected) {
                Icon(Icons.Default.Refresh, contentDescription = "Refresh")
                Spacer(Modifier.width(4.dp))
                Text("Refresh")
            }
        }

        if (!vm.status.controllerConnected) {
            Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                Text("Connect in Controller Mode with your server token to view devices.", color = Color(0xFFA1A1AA))
            }
            return
        }

        LazyColumn(verticalArrangement = Arrangement.spacedBy(10.dp)) {
            items(vm.clients, key = { it.id }) { client ->
                Card(
                    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            Column {
                                Text(client.hostname, fontWeight = FontWeight.Bold, fontSize = 16.sp)
                                Text(
                                    "${client.os.uppercase()} • ${client.rttMs} ms",
                                    fontSize = 12.sp,
                                    color = Color(0xFF38BDF8),
                                )
                            }
                            client.telemetry?.batteryPercent?.let { bat ->
                                Text(
                                    "🔋 $bat%${if (client.telemetry.charging == true) " ⚡" else ""}",
                                    fontSize = 12.sp,
                                    color = Color(0xFF22C55E),
                                )
                            }
                        }

                        client.telemetry?.let { t ->
                            Text(
                                "CPU ${"%.0f".format(t.cpuPercent)}% • RAM ${t.memUsedMb}/${t.memTotalMb} MB • Disk ${t.diskFreeGb}/${t.diskTotalGb} GB free",
                                fontSize = 11.sp,
                                color = Color(0xFFA1A1AA),
                            )
                        }

                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.fillMaxWidth()) {
                            FilledTonalButton(onClick = { onOpenScreen(client.id) }, modifier = Modifier.weight(1f)) {
                                Text("Screen", fontSize = 12.sp)
                            }
                            FilledTonalButton(onClick = { onOpenTerminal(client.id) }, modifier = Modifier.weight(1f)) {
                                Text("Terminal", fontSize = 12.sp)
                            }
                            FilledTonalButton(onClick = { onOpenFiles(client.id) }, modifier = Modifier.weight(1f)) {
                                Text("Files", fontSize = 12.sp)
                            }
                        }

                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(onClick = { vm.sendPower(client.id, "lock") }) { Text("Lock", fontSize = 11.sp) }
                            OutlinedButton(onClick = { vm.sendPower(client.id, "wake") }) { Text("Wake", fontSize = 11.sp) }
                            OutlinedButton(onClick = { vm.sendPower(client.id, "sleep") }) { Text("Sleep", fontSize = 11.sp) }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun RemoteDesktopScreen(vm: BridgeViewModel) {
    var canvasSize by remember { mutableStateOf(IntSize.Zero) }
    var textToSend by remember { mutableStateOf("") }

    Column(modifier = Modifier.fillMaxSize().padding(8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                listOf("auto", "high", "balanced", "low").forEach { q ->
                    FilterChip(
                        selected = vm.rdpQuality == q,
                        onClick = { vm.setRdpQualityMode(q) },
                        label = { Text(q.uppercase(), fontSize = 10.sp) },
                    )
                }
            }
            if (vm.status.rdpActive) {
                TextButton(onClick = { vm.closeRdp() }) { Text("Stop", color = Color(0xFFEF4444)) }
            }
        }

        Box(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f)
                .background(Color.Black, RoundedCornerShape(8.dp))
                .onSizeChanged { canvasSize = it }
                .pointerInput(vm.status.rdpActive) {
                    detectTapGestures(
                        onTap = { offset ->
                            if (canvasSize.width > 0 && canvasSize.height > 0) {
                                vm.rdpTap(
                                    offset.x / canvasSize.width.toFloat(),
                                    offset.y / canvasSize.height.toFloat(),
                                    rightClick = false,
                                )
                            }
                        },
                        onLongPress = { offset ->
                            if (canvasSize.width > 0 && canvasSize.height > 0) {
                                vm.rdpTap(
                                    offset.x / canvasSize.width.toFloat(),
                                    offset.y / canvasSize.height.toFloat(),
                                    rightClick = true,
                                )
                            }
                        },
                    )
                }
                .pointerInput(vm.status.rdpActive) {
                    detectDragGestures { change, dragAmount ->
                        change.consume()
                        if (canvasSize.width > 0 && canvasSize.height > 0) {
                            vm.rdpMove(
                                change.position.x / canvasSize.width.toFloat(),
                                change.position.y / canvasSize.height.toFloat(),
                            )
                            if (kotlin.math.abs(dragAmount.y) > 12f) {
                                vm.rdpScroll(0f, -dragAmount.y / 40f)
                            }
                        }
                    }
                },
            contentAlignment = Alignment.Center,
        ) {
            val bmp = vm.rdpBitmap
            if (bmp != null) {
                Image(
                    bitmap = bmp.asImageBitmap(),
                    contentDescription = "Remote Desktop",
                    modifier = Modifier.fillMaxSize(),
                    contentScale = ContentScale.Fit,
                )
            } else {
                Text(
                    if (vm.status.rdpActive) "Waiting for remote video frames..."
                    else "Select a device and tap Screen to start Remote Desktop.",
                    color = Color(0xFFA1A1AA),
                    fontSize = 13.sp,
                )
            }
        }

        Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
            OutlinedTextField(
                value = textToSend,
                onValueChange = { textToSend = it },
                placeholder = { Text("Type text to send...") },
                singleLine = true,
                modifier = Modifier.weight(1f),
            )
            Button(onClick = {
                vm.rdpSendText(textToSend)
                textToSend = ""
            }) { Text("Send") }
        }

        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            listOf("enter" to "Enter", "backspace" to "Bksp", "esc" to "Esc", "tab" to "Tab").forEach { (key, label) ->
                OutlinedButton(onClick = { vm.rdpSpecialKey(key) }, modifier = Modifier.weight(1f)) {
                    Text(label, fontSize = 11.sp)
                }
            }
        }
    }
}

@Composable
private fun TerminalScreen(vm: BridgeViewModel) {
    var cmdInput by remember { mutableStateOf("") }
    val scroll = rememberScrollState()

    LaunchedEffect(vm.terminalText.length) {
        scroll.animateScrollTo(scroll.maxValue)
    }

    Column(modifier = Modifier.fillMaxSize().padding(10.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                if (vm.status.terminalActive) "Interactive Terminal (Live)" else "Terminal Inactive",
                fontWeight = FontWeight.SemiBold,
            )
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                OutlinedButton(onClick = { vm.interruptTerminal() }, enabled = vm.status.terminalActive) {
                    Text("Ctrl+C", fontSize = 11.sp)
                }
                OutlinedButton(onClick = { vm.closeTerminal() }, enabled = vm.status.terminalActive) {
                    Text("Close", fontSize = 11.sp)
                }
            }
        }

        Box(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f)
                .background(Color(0xFF050507), RoundedCornerShape(8.dp))
                .padding(10.dp)
                .verticalScroll(scroll)
        ) {
            Text(
                text = vm.terminalText.ifEmpty { "Select a device and open Terminal to run commands." },
                fontFamily = FontFamily.Monospace,
                fontSize = 12.sp,
                color = Color(0xFF22C55E),
            )
        }

        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            OutlinedTextField(
                value = cmdInput,
                onValueChange = { cmdInput = it },
                placeholder = { Text("Command...") },
                singleLine = true,
                modifier = Modifier.weight(1f),
            )
            Button(
                onClick = {
                    vm.sendTerminalCommand(cmdInput)
                    cmdInput = ""
                },
                enabled = vm.status.terminalActive && cmdInput.isNotBlank(),
            ) {
                Text("Run")
            }
        }
    }
}

@Composable
private fun FilesScreen(vm: BridgeViewModel) {
    val uploadPicker = rememberLauncherForActivityResult(ActivityResultContracts.GetContent()) { uri ->
        uri?.let { vm.uploadUriToRemote(it) }
    }

    Column(modifier = Modifier.fillMaxSize().padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = "/${vm.currentRemotePath}",
                fontFamily = FontFamily.Monospace,
                fontSize = 13.sp,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                if (vm.currentRemotePath.isNotEmpty()) {
                    OutlinedButton(onClick = {
                        val parent = vm.currentRemotePath.substringBeforeLast('/', "")
                        vm.loadRemoteFiles(parent)
                    }) { Text("Up", fontSize = 11.sp) }
                }
                FilledTonalButton(
                    onClick = { uploadPicker.launch("*/*") },
                    enabled = vm.selectedClientId != null && vm.status.controllerConnected,
                ) {
                    Text("Upload", fontSize = 11.sp)
                }
            }
        }

        if (vm.selectedClientId == null) {
            Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                Text("Select a device in the Devices tab first.", color = Color(0xFFA1A1AA))
            }
            return
        }

        LazyColumn(verticalArrangement = Arrangement.spacedBy(6.dp)) {
            items(vm.remoteFiles, key = { "${it.isDir}:${it.name}" }) { entry ->
                Card(
                    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surface),
                    modifier = Modifier
                        .fillMaxWidth()
                        .clickable {
                            if (entry.isDir) {
                                val next = if (vm.currentRemotePath.isEmpty()) entry.name
                                else "${vm.currentRemotePath}/${entry.name}"
                                vm.loadRemoteFiles(next)
                            } else {
                                vm.downloadRemoteFile(entry)
                            }
                        },
                ) {
                    Row(
                        modifier = Modifier.padding(12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Icon(
                            imageVector = if (entry.isDir) Icons.Default.Folder else Icons.Default.InsertDriveFile,
                            contentDescription = null,
                            tint = if (entry.isDir) Color(0xFF38BDF8) else Color(0xFFA1A1AA),
                        )
                        Column(modifier = Modifier.weight(1f)) {
                            Text(entry.name, fontWeight = FontWeight.Medium, maxLines = 1, overflow = TextOverflow.Ellipsis)
                            Text(
                                if (entry.isDir) "Directory" else formatBytes(entry.size),
                                fontSize = 11.sp,
                                color = Color(0xFFA1A1AA),
                            )
                        }
                        if (!entry.isDir) {
                            Icon(Icons.Default.Download, contentDescription = "Download", tint = Color(0xFF22C55E))
                        }
                    }
                }
            }
        }
    }
}

private fun formatBytes(bytes: Long): String = when {
    bytes >= 1_073_741_824 -> "${"%.1f".format(bytes / 1_073_741_824.0)} GB"
    bytes >= 1_048_576 -> "${"%.1f".format(bytes / 1_048_576.0)} MB"
    bytes >= 1_024 -> "${"%.1f".format(bytes / 1_024.0)} KB"
    else -> "$bytes B"
}
