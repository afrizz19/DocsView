package com.docsview.app

import android.app.Activity
import android.app.UiModeManager
import android.content.Context
import android.content.res.Configuration
import android.os.Build
import org.json.JSONArray
import org.json.JSONObject

enum class ThemeMode(val storageValue: String, val displayLabel: String) {
    SYSTEM("system", "System"),
    LIGHT("light", "Light"),
    DARK("dark", "Dark"),
    ;

    fun next(): ThemeMode = when (this) {
        SYSTEM -> LIGHT
        LIGHT -> DARK
        DARK -> SYSTEM
    }

    companion object {
        fun fromStorage(raw: String?): ThemeMode =
            entries.firstOrNull { it.storageValue == raw } ?: SYSTEM
    }
}

data class RecentFileEntry(
    val uri: String,
    val displayName: String,
    val formatLabel: String,
    val lastPosition: Long,
    val timestamp: Long,
)

/**
 * Lightweight local persistence for recent files and theme preference.
 * Uses Android built-in SharedPreferences + org.json with strict size caps.
 */
object RecentFilesStore {
    const val MAX_RECENTS = 25

    private const val PREFS_NAME = "docs_view_prefs"
    private const val KEY_RECENTS = "recent_files_json"
    private const val KEY_THEME_MODE = "theme_mode"

    private const val MAX_URI_LEN = 2048
    private const val MAX_NAME_LEN = 256
    private const val MAX_LABEL_LEN = 64

    private val lock = Any()

    fun getRecents(context: Context): List<RecentFileEntry> = synchronized(lock) {
        readRecentsLocked(context)
    }

    fun recordOpen(
        context: Context,
        uri: String,
        displayName: String,
        formatLabel: String,
        initialPosition: Long? = null,
    ) = synchronized(lock) {
        val cleanUri = uri.trim().take(MAX_URI_LEN)
        if (cleanUri.isEmpty()) return

        val existing = readRecentsLocked(context).toMutableList()
        val prevIdx = existing.indexOfFirst { it.uri == cleanUri }
        val keptPosition = initialPosition?.coerceAtLeast(0L)
            ?: if (prevIdx >= 0) existing[prevIdx].lastPosition else 0L
        if (prevIdx >= 0) {
            existing.removeAt(prevIdx)
        }

        val entry = RecentFileEntry(
            uri = cleanUri,
            displayName = displayName.trim().ifEmpty { "Document" }.take(MAX_NAME_LEN),
            formatLabel = formatLabel.trim().take(MAX_LABEL_LEN),
            lastPosition = keptPosition,
            timestamp = System.currentTimeMillis(),
        )
        existing.add(0, entry)
        writeRecentsLocked(context, existing)
    }

    fun updatePosition(
        context: Context,
        uri: String,
        position: Long,
        displayName: String? = null,
        formatLabel: String? = null,
    ) = synchronized(lock) {
        val cleanUri = uri.trim().take(MAX_URI_LEN)
        if (cleanUri.isEmpty()) return

        val safePos = position.coerceAtLeast(0L)
        val existing = readRecentsLocked(context).toMutableList()
        val idx = existing.indexOfFirst { it.uri == cleanUri }
        if (idx >= 0) {
            val prev = existing[idx]
            existing[idx] = prev.copy(
                displayName = displayName?.trim()?.takeIf { it.isNotEmpty() }?.take(MAX_NAME_LEN) ?: prev.displayName,
                formatLabel = formatLabel?.trim()?.takeIf { it.isNotEmpty() }?.take(MAX_LABEL_LEN) ?: prev.formatLabel,
                lastPosition = safePos,
                timestamp = System.currentTimeMillis(),
            )
            writeRecentsLocked(context, existing)
        } else if (!displayName.isNullOrBlank()) {
            existing.add(
                0,
                RecentFileEntry(
                    uri = cleanUri,
                    displayName = displayName.trim().take(MAX_NAME_LEN),
                    formatLabel = formatLabel?.trim().orEmpty().take(MAX_LABEL_LEN),
                    lastPosition = safePos,
                    timestamp = System.currentTimeMillis(),
                ),
            )
            writeRecentsLocked(context, existing)
        }
    }

    fun getLastPosition(context: Context, uri: String): Long = synchronized(lock) {
        val cleanUri = uri.trim()
        if (cleanUri.isEmpty()) return 0L
        readRecentsLocked(context).firstOrNull { it.uri == cleanUri }?.lastPosition ?: 0L
    }

    fun remove(context: Context, uri: String) = synchronized(lock) {
        val existing = readRecentsLocked(context).filterNot { it.uri == uri }
        writeRecentsLocked(context, existing)
    }

    fun clear(context: Context) = synchronized(lock) {
        prefs(context).edit().remove(KEY_RECENTS).apply()
    }

    /** Packs spreadsheet (sheetIndex, row) into a non-negative Long so sheet 0 row R == R. */
    fun encodeSheetPosition(sheetIndex: Int, row: Int): Long {
        val safeSheet = sheetIndex.coerceIn(0, 0x7FFF_FFFF)
        val safeRow = row.coerceAtLeast(0)
        return (safeSheet.toLong() shl 32) or (safeRow.toLong() and 0xFFFF_FFFFL)
    }

    fun decodeSheetIndex(encoded: Long): Int =
        if (encoded <= 0L) 0 else ((encoded ushr 32) and 0x7FFF_FFFFL).toInt()

    fun decodeSheetRow(encoded: Long): Int =
        if (encoded <= 0L) 0 else (encoded and 0xFFFF_FFFFL).toInt()

    fun getThemeMode(context: Context): ThemeMode {
        return ThemeMode.fromStorage(prefs(context).getString(KEY_THEME_MODE, ThemeMode.SYSTEM.storageValue))
    }

    fun setThemeMode(context: Context, mode: ThemeMode) {
        prefs(context).edit().putString(KEY_THEME_MODE, mode.storageValue).apply()
        applyThemeMode(context, mode)
    }

    fun cycleThemeMode(context: Context): ThemeMode {
        val next = getThemeMode(context).next()
        setThemeMode(context, next)
        return next
    }

    fun applyThemeMode(context: Context, mode: ThemeMode = getThemeMode(context)) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val uiMode = context.getSystemService(UiModeManager::class.java) ?: return
            val target = when (mode) {
                ThemeMode.SYSTEM -> UiModeManager.MODE_NIGHT_AUTO
                ThemeMode.LIGHT -> UiModeManager.MODE_NIGHT_NO
                ThemeMode.DARK -> UiModeManager.MODE_NIGHT_YES
            }
            try {
                uiMode.setApplicationNightMode(target)
            } catch (_: Throwable) {
                // Ignore if device restricts runtime night-mode override.
            }
        }
    }

    /**
     * Call in Activity.onCreate before setContentView on API 26-30 where
     * UiModeManager.setApplicationNightMode is unavailable. No-op on API 31+.
     */
    @Suppress("DEPRECATION")
    fun applyLegacyThemeIfNeeded(activity: Activity) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) return
        val mode = getThemeMode(activity)
        if (mode == ThemeMode.SYSTEM) return
        val config = Configuration(activity.resources.configuration)
        val nightBits = if (mode == ThemeMode.DARK) {
            Configuration.UI_MODE_NIGHT_YES
        } else {
            Configuration.UI_MODE_NIGHT_NO
        }
        val nextUiMode = (config.uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or nightBits
        if (config.uiMode != nextUiMode) {
            config.uiMode = nextUiMode
            activity.resources.updateConfiguration(config, activity.resources.displayMetrics)
        }
    }

    fun isDarkTheme(context: Context): Boolean {
        return when (getThemeMode(context)) {
            ThemeMode.DARK -> true
            ThemeMode.LIGHT -> false
            ThemeMode.SYSTEM -> {
                val mask = context.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK
                mask == Configuration.UI_MODE_NIGHT_YES
            }
        }
    }

    private fun prefs(context: Context) =
        context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

    private fun readRecentsLocked(context: Context): List<RecentFileEntry> {
        val raw = prefs(context).getString(KEY_RECENTS, null) ?: return emptyList()
        if (raw.isBlank()) return emptyList()
        return try {
            val arr = JSONArray(raw)
            val list = ArrayList<RecentFileEntry>(arr.length().coerceAtMost(MAX_RECENTS))
            val seen = HashSet<String>()
            for (i in 0 until arr.length()) {
                val obj = arr.optJSONObject(i) ?: continue
                val uri = obj.optString("uri", "").trim().take(MAX_URI_LEN)
                if (uri.isEmpty() || !seen.add(uri)) continue
                val name = obj.optString("displayName", "Document").trim().ifEmpty { "Document" }.take(MAX_NAME_LEN)
                val label = obj.optString("formatLabel", "").trim().take(MAX_LABEL_LEN)
                val pos = obj.optLong("lastPosition", 0L).coerceAtLeast(0L)
                val ts = obj.optLong("timestamp", 0L).coerceAtLeast(0L)
                list.add(RecentFileEntry(uri, name, label, pos, ts))
                if (list.size >= MAX_RECENTS) break
            }
            list.sortedByDescending { it.timestamp }
        } catch (_: Throwable) {
            emptyList()
        }
    }

    private fun writeRecentsLocked(context: Context, entries: List<RecentFileEntry>) {
        val capped = entries
            .filter { it.uri.isNotBlank() }
            .distinctBy { it.uri }
            .sortedByDescending { it.timestamp }
            .take(MAX_RECENTS)
        val arr = JSONArray()
        for (entry in capped) {
            val obj = JSONObject().apply {
                put("uri", entry.uri.take(MAX_URI_LEN))
                put("displayName", entry.displayName.take(MAX_NAME_LEN))
                put("formatLabel", entry.formatLabel.take(MAX_LABEL_LEN))
                put("lastPosition", entry.lastPosition.coerceAtLeast(0L))
                put("timestamp", entry.timestamp.coerceAtLeast(0L))
            }
            arr.put(obj)
        }
        prefs(context).edit().putString(KEY_RECENTS, arr.toString()).apply()
    }
}
