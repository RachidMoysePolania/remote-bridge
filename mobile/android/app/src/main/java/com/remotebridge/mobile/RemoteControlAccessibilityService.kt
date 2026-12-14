package com.remotebridge.mobile

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Path
import android.os.Build
import android.os.Bundle
import android.util.DisplayMetrics
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import kotlin.math.hypot

/**
 * Official Android AccessibilityService that injects touch taps, drags, scroll swipes,
 * Back/Home/Recents/Lock actions, and keyboard text sent from the Remote Bridge Server PC.
 */
class RemoteControlAccessibilityService : AccessibilityService() {

    private var lastXNorm: Float = 0.5f
    private var lastYNorm: Float = 0.5f
    private var leftDown: Boolean = false
    private var dragStartX: Float = 0f
    private var dragStartY: Float = 0f
    private var dragStartMs: Long = 0L

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
    }

    override fun onUnbind(intent: android.content.Intent?): Boolean {
        if (instance === this) {
            instance = null
        }
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        if (instance === this) {
            instance = null
        }
        super.onDestroy()
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // State is queried on demand when remote input arrives
    }

    override fun onInterrupt() {}

    private fun screenDimensions(): Pair<Float, Float> {
        val wm = getSystemService(Context.WINDOW_SERVICE) as WindowManager
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = wm.maximumWindowMetrics.bounds
            bounds.width().toFloat().coerceAtLeast(1f) to bounds.height().toFloat().coerceAtLeast(1f)
        } else {
            @Suppress("DEPRECATION")
            val dm = DisplayMetrics()
            @Suppress("DEPRECATION")
            wm.defaultDisplay.getRealMetrics(dm)
            dm.widthPixels.toFloat().coerceAtLeast(1f) to dm.heightPixels.toFloat().coerceAtLeast(1f)
        }
    }

    fun handleInput(ev: IncomingRdpInput) {
        val (w, h) = screenDimensions()
        when (ev) {
            is IncomingRdpInput.MouseMove -> {
                lastXNorm = ev.xNorm.coerceIn(0f, 1f)
                lastYNorm = ev.yNorm.coerceIn(0f, 1f)
            }
            is IncomingRdpInput.MouseDown -> {
                val px = lastXNorm * w
                val py = lastYNorm * h
                when (ev.button) {
                    0 -> {
                        leftDown = true
                        dragStartX = px
                        dragStartY = py
                        dragStartMs = System.currentTimeMillis()
                    }
                    1 -> performGlobalAction(GLOBAL_ACTION_BACK)
                    2 -> performGlobalAction(GLOBAL_ACTION_HOME)
                }
            }
            is IncomingRdpInput.MouseUp -> {
                if (ev.button == 0 && leftDown) {
                    leftDown = false
                    val endX = lastXNorm * w
                    val endY = lastYNorm * h
                    val dist = hypot((endX - dragStartX).toDouble(), (endY - dragStartY).toDouble())
                    if (dist < 24.0) {
                        val dur = (System.currentTimeMillis() - dragStartMs).coerceIn(45L, 700L)
                        performTap(endX, endY, dur)
                    } else {
                        val dur = (System.currentTimeMillis() - dragStartMs).coerceIn(140L, 600L)
                        performSwipe(dragStartX, dragStartY, endX, endY, dur)
                    }
                }
            }
            is IncomingRdpInput.MouseScroll -> {
                val cx = (lastXNorm * w).coerceIn(w * 0.1f, w * 0.9f)
                val cy = (lastYNorm * h).coerceIn(h * 0.15f, h * 0.85f)
                val stepY = (ev.dy * 120f).coerceIn(-h * 0.35f, h * 0.35f)
                val stepX = (ev.dx * 120f).coerceIn(-w * 0.35f, w * 0.35f)
                val targetX = (cx + stepX).coerceIn(10f, w - 10f)
                val targetY = (cy + stepY).coerceIn(10f, h - 10f)
                if (hypot((targetX - cx).toDouble(), (targetY - cy).toDouble()) > 12.0) {
                    performSwipe(cx, cy, targetX, targetY, 180L)
                }
            }
            is IncomingRdpInput.KeyChar -> insertText(ev.ch)
            is IncomingRdpInput.PasteText -> insertText(ev.text)
            is IncomingRdpInput.SpecialKey -> handleSpecialKey(ev.key)
            is IncomingRdpInput.Shortcut -> handleShortcut(ev.name)
            is IncomingRdpInput.Power -> {
                if (ev.action == "lock" && Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                    performGlobalAction(GLOBAL_ACTION_LOCK_SCREEN)
                }
            }
        }
    }

    private fun performTap(x: Float, y: Float, durationMs: Long) {
        val path = Path().apply { moveTo(x, y) }
        val stroke = GestureDescription.StrokeDescription(path, 0L, durationMs)
        dispatchGesture(GestureDescription.Builder().addStroke(stroke).build(), null, null)
    }

    private fun performSwipe(x1: Float, y1: Float, x2: Float, y2: Float, durationMs: Long) {
        val path = Path().apply {
            moveTo(x1, y1)
            lineTo(x2, y2)
        }
        val stroke = GestureDescription.StrokeDescription(path, 0L, durationMs)
        dispatchGesture(GestureDescription.Builder().addStroke(stroke).build(), null, null)
    }

    private fun handleSpecialKey(key: String) {
        when (key.lowercase()) {
            "escape" -> performGlobalAction(GLOBAL_ACTION_BACK)
            "home" -> performGlobalAction(GLOBAL_ACTION_HOME)
            "backspace", "delete" -> deleteLastCharInFocusedInput()
            "space" -> insertText(" ")
            "enter", "return" -> {
                val node = findFocusedEditableNode()
                if (node != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    node.performAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.id)
                }
            }
            "up" -> {
                val (w, h) = screenDimensions()
                performSwipe(w * 0.5f, h * 0.35f, w * 0.5f, h * 0.65f, 180L)
            }
            "down" -> {
                val (w, h) = screenDimensions()
                performSwipe(w * 0.5f, h * 0.65f, w * 0.5f, h * 0.35f, 180L)
            }
            "left" -> {
                val (w, h) = screenDimensions()
                performSwipe(w * 0.25f, h * 0.5f, w * 0.75f, h * 0.5f, 180L)
            }
            "right" -> {
                val (w, h) = screenDimensions()
                performSwipe(w * 0.75f, h * 0.5f, w * 0.25f, h * 0.5f, 180L)
            }
        }
    }

    private fun handleShortcut(name: String) {
        when (name.lowercase()) {
            "back" -> performGlobalAction(GLOBAL_ACTION_BACK)
            "home" -> performGlobalAction(GLOBAL_ACTION_HOME)
            "recents" -> performGlobalAction(GLOBAL_ACTION_RECENTS)
            "paste" -> findFocusedEditableNode()?.performAction(AccessibilityNodeInfo.ACTION_PASTE)
            "copy" -> findFocusedEditableNode()?.performAction(AccessibilityNodeInfo.ACTION_COPY)
            "cut" -> findFocusedEditableNode()?.performAction(AccessibilityNodeInfo.ACTION_CUT)
        }
    }

    private fun findFocusedEditableNode(): AccessibilityNodeInfo? {
        val root = rootInActiveWindow ?: return null
        val focused = root.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
        if (focused != null && focused.isEditable) return focused
        return findEditableRecursive(root)
    }

    private fun findEditableRecursive(node: AccessibilityNodeInfo?): AccessibilityNodeInfo? {
        if (node == null) return null
        if (node.isEditable && node.isFocused) return node
        for (i in 0 until node.childCount) {
            val found = findEditableRecursive(node.getChild(i))
            if (found != null) return found
        }
        return null
    }

    private fun insertText(text: String) {
        if (text.isEmpty()) return
        val node = findFocusedEditableNode()
        if (node != null) {
            val existing = node.text?.toString() ?: ""
            val updated = existing + text
            val args = Bundle().apply {
                putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, updated)
            }
            if (!node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)) {
                copyToClipboard(text)
                node.performAction(AccessibilityNodeInfo.ACTION_PASTE)
            }
        } else {
            copyToClipboard(text)
        }
    }

    private fun deleteLastCharInFocusedInput() {
        val node = findFocusedEditableNode() ?: return
        val existing = node.text?.toString() ?: return
        if (existing.isEmpty()) return
        val args = Bundle().apply {
            putCharSequence(
                AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE,
                existing.dropLast(1),
            )
        }
        node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
    }

    private fun copyToClipboard(text: String) {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
        cm.setPrimaryClip(ClipData.newPlainText("Remote Bridge", text))
    }

    companion object {
        @Volatile
        var instance: RemoteControlAccessibilityService? = null
            private set

        val isEnabled: Boolean
            get() = instance != null
    }
}
