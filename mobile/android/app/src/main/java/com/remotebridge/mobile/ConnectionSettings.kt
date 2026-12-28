package com.remotebridge.mobile

import android.content.Context

enum class ConnectionMethod(
    val label: String,
    val fieldLabel: String,
    val help: String,
) {
    Tailscale(
        label = "Tailscale",
        fieldLabel = "Tailscale IP or name",
        help = "Copy the address from the server's Tailscale card, for example 100.101.102.103 or " +
            "my-pc.tail1234.ts.net. Works from any network. Leave it empty to search this Wi-Fi.",
    ),
    Lan(
        label = "Local",
        fieldLabel = "Local IP (empty = search)",
        help = "For a phone on the same Wi-Fi as the server. Leave it empty to find the server " +
            "automatically, or enter its address, for example 192.168.1.50.",
    ),
    PublicUrl(
        label = "Public URL",
        fieldLabel = "Relay URL",
        help = "The https:// address shown by the server when its public tunnel is on.",
    );

    /** The target string `mobile-core` expects, or null when an address is still needed. */
    fun target(address: String): String? {
        val trimmed = address.trim()
        return when {
            trimmed.isNotEmpty() -> trimmed
            this == PublicUrl -> null
            else -> "auto"
        }
    }
}

/** Remembers the method and each method's address. The token is never written to storage. */
class ConnectionStore(context: Context) {
    private val prefs = context.getSharedPreferences("connection", Context.MODE_PRIVATE)

    fun method(): ConnectionMethod =
        ConnectionMethod.entries.find { it.name == prefs.getString("method", null) }
            ?: ConnectionMethod.Tailscale

    fun addresses(): Map<ConnectionMethod, String> =
        ConnectionMethod.entries.associateWith { prefs.getString("address_${it.name}", "").orEmpty() }

    fun save(method: ConnectionMethod, addresses: Map<ConnectionMethod, String>) {
        prefs.edit().apply {
            putString("method", method.name)
            addresses.forEach { (key, value) -> putString("address_${key.name}", value.trim()) }
        }.apply()
    }
}
