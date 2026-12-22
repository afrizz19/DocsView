package com.docsview.app

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
import android.graphics.Typeface
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.text.TextUtils
import android.view.Gravity
import android.view.View
import android.widget.ImageButton
import android.widget.LinearLayout
import android.widget.TextView
import com.docsview.core.FormatCapability
import com.docsview.core.coreHello
import com.docsview.core.supportedFormats
import java.io.IOException
import java.text.DateFormat
import java.util.Date
import java.util.concurrent.Executors

class MainActivity : Activity() {
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private lateinit var errorBanner: TextView
    private lateinit var themeToggleLabel: TextView
    private lateinit var recentSection: LinearLayout
    private lateinit var recentContainer: LinearLayout

    override fun onCreate(savedInstanceState: Bundle?) {
        RecentFilesStore.applyLegacyThemeIfNeeded(this)
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)
        FileRouter.applySystemBarInsets(findViewById(R.id.mainRoot))

        errorBanner = findViewById(R.id.errorBanner)
        themeToggleLabel = findViewById(R.id.themeToggleLabel)
        recentSection = findViewById(R.id.recentSection)
        recentContainer = findViewById(R.id.recentContainer)
        val status = findViewById<TextView>(R.id.rustStatusText)
        val formatsContainer = findViewById<LinearLayout>(R.id.formatsContainer)

        updateThemeLabel()
        findViewById<View>(R.id.themeToggleButton).setOnClickListener {
            val next = RecentFilesStore.cycleThemeMode(this)
            themeToggleLabel.text = next.displayLabel
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) {
                recreate()
            }
        }

        findViewById<View>(R.id.clearRecentButton).setOnClickListener {
            RecentFilesStore.clear(this)
            refreshRecents()
        }

        status.text = try {
            coreHello("Android")
        } catch (t: Throwable) {
            showError("Rust core failed to load: ${t.message}")
            "Core unavailable"
        }

        try {
            populateFormats(formatsContainer, supportedFormats())
        } catch (_: Throwable) {
            // Core error already displayed above.
        }

        findViewById<View>(R.id.openFileButton).setOnClickListener {
            launchFilePicker()
        }

        refreshRecents()
        intent?.getStringExtra(EXTRA_ERROR)?.let(::showError)
    }

    override fun onResume() {
        super.onResume()
        updateThemeLabel()
        refreshRecents()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        intent.getStringExtra(EXTRA_ERROR)?.let(::showError)
    }

    private fun updateThemeLabel() {
        themeToggleLabel.text = RecentFilesStore.getThemeMode(this).displayLabel
    }

    private fun launchFilePicker() {
        hideError()
        val picker = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
        }
        try {
            @Suppress("DEPRECATION")
            startActivityForResult(picker, REQ_OPEN_FILE)
        } catch (_: ActivityNotFoundException) {
            showError("No system file picker is available on this device.")
        }
    }

    @Suppress("DEPRECATION")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != REQ_OPEN_FILE || resultCode != RESULT_OK) return
        val uri = data?.data ?: return

        try {
            val takeFlags = data.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION
            contentResolver.takePersistableUriPermission(
                uri,
                if (takeFlags != 0) takeFlags else Intent.FLAG_GRANT_READ_URI_PERMISSION,
            )
        } catch (_: SecurityException) {
            // Some document providers do not grant persistable permissions.
        } catch (_: IllegalArgumentException) {
            // Ignore providers rejecting persistable flags.
        }

        val mime = data.type
        openUri(uri, mime, fromRecents = false, fallbackName = null)
    }

    private fun openUri(uri: Uri, mime: String?, fromRecents: Boolean, fallbackName: String?) {
        hideError()
        ioExecutor.execute {
            try {
                val info = FileRouter.inspect(applicationContext, uri, mime)
                val label = info.detection.language ?: info.detection.displayLabel
                RecentFilesStore.recordOpen(
                    context = applicationContext,
                    uri = uri.toString(),
                    displayName = info.displayName,
                    formatLabel = label,
                )
                val targetIntent = FileRouter.buildViewerIntent(this, info)
                runOnUiThread {
                    if (!isDestroyed && !isFinishing) {
                        startActivity(targetIntent)
                    }
                }
            } catch (_: SecurityException) {
                runOnUiThread {
                    val name = fallbackName ?: "this file"
                    showError(
                        if (fromRecents) {
                            "Access to \"$name\" was revoked. Pick it again using Open file."
                        } else {
                            "Permission denied for \"$name\"."
                        },
                    )
                }
            } catch (_: IOException) {
                runOnUiThread {
                    val name = fallbackName ?: "this file"
                    showError(
                        if (fromRecents) {
                            "Could not reopen \"$name\". It may have been moved or deleted."
                        } else {
                            getString(R.string.error_open_failed)
                        },
                    )
                }
            } catch (t: Throwable) {
                runOnUiThread {
                    showError(FileRouter.formatError(t, getString(R.string.error_open_failed)))
                }
            }
        }
    }

    private fun refreshRecents() {
        val entries = RecentFilesStore.getRecents(this)
        recentContainer.removeAllViews()
        if (entries.isEmpty()) {
            recentSection.visibility = View.GONE
            return
        }
        recentSection.visibility = View.VISIBLE
        val dp = resources.displayMetrics.density

        entries.forEach { entry ->
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setBackgroundResource(R.drawable.bg_card)
                isClickable = true
                isFocusable = true
                setPadding(
                    (14 * dp).toInt(),
                    (12 * dp).toInt(),
                    (8 * dp).toInt(),
                    (12 * dp).toInt(),
                )
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                ).apply {
                    bottomMargin = (8 * dp).toInt()
                }
                setOnClickListener {
                    val parsed = try {
                        Uri.parse(entry.uri)
                    } catch (_: Throwable) {
                        null
                    }
                    if (parsed == null) {
                        showError("Saved reference for \"${entry.displayName}\" is invalid.")
                    } else {
                        openUri(parsed, mime = null, fromRecents = true, fallbackName = entry.displayName)
                    }
                }
            }

            val textCol = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            }

            val title = TextView(this).apply {
                text = entry.displayName
                textSize = 14f
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.MIDDLE
                setTypeface(null, Typeface.BOLD)
                setTextColor(getColor(R.color.text_primary))
            }

            val metaParts = mutableListOf<String>()
            if (entry.formatLabel.isNotBlank()) metaParts.add(entry.formatLabel)
            if (entry.timestamp > 0L) metaParts.add(formatRelativeTime(entry.timestamp))
            val subtitle = TextView(this).apply {
                text = metaParts.joinToString(" · ")
                textSize = 12f
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.END
                setTextColor(getColor(R.color.text_secondary))
                setPadding(0, (2 * dp).toInt(), 0, 0)
            }

            val removeBtn = ImageButton(this).apply {
                setImageResource(R.drawable.ic_close)
                contentDescription = getString(R.string.remove_recent)
                background = null
                setPadding((8 * dp).toInt(), (8 * dp).toInt(), (8 * dp).toInt(), (8 * dp).toInt())
                layoutParams = LinearLayout.LayoutParams(
                    (36 * dp).toInt(),
                    (36 * dp).toInt(),
                )
                setOnClickListener {
                    RecentFilesStore.remove(this@MainActivity, entry.uri)
                    refreshRecents()
                }
            }

            textCol.addView(title)
            textCol.addView(subtitle)
            row.addView(textCol)
            row.addView(removeBtn)
            recentContainer.addView(row)
        }
    }

    private fun formatRelativeTime(timestampMs: Long): String {
        val diff = (System.currentTimeMillis() - timestampMs).coerceAtLeast(0L)
        val mins = diff / 60_000L
        val hours = mins / 60L
        val days = hours / 24L
        return when {
            mins < 1L -> "Just now"
            mins < 60L -> "${mins}m ago"
            hours < 24L -> "${hours}h ago"
            days < 7L -> "${days}d ago"
            else -> DateFormat.getDateInstance(DateFormat.SHORT).format(Date(timestampMs))
        }
    }

    private fun populateFormats(container: LinearLayout, capabilities: List<FormatCapability>) {
        container.removeAllViews()
        val dp = resources.displayMetrics.density
        capabilities.forEach { cap ->
            val row = LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setBackgroundResource(R.drawable.bg_card)
                setPadding(
                    (16 * dp).toInt(),
                    (14 * dp).toInt(),
                    (16 * dp).toInt(),
                    (14 * dp).toInt(),
                )
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                ).apply {
                    bottomMargin = (10 * dp).toInt()
                }
            }

            val textCol = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            }

            val title = TextView(this).apply {
                text = cap.label
                textSize = 15f
                setTypeface(null, Typeface.BOLD)
                setTextColor(getColor(R.color.text_primary))
            }

            val ext = TextView(this).apply {
                text = cap.extensions
                textSize = 12f
                setTextColor(getColor(R.color.text_secondary))
                setPadding(0, (2 * dp).toInt(), 0, 0)
            }

            val badge = TextView(this).apply {
                text = if (cap.ready) getString(R.string.badge_ready) else cap.phase
                textSize = 11f
                setTypeface(null, Typeface.BOLD)
                setTextColor(getColor(if (cap.ready) R.color.accent else R.color.text_secondary))
                setBackgroundResource(if (cap.ready) R.drawable.bg_pill_ready else R.drawable.bg_pill)
                setPadding(
                    (10 * dp).toInt(),
                    (4 * dp).toInt(),
                    (10 * dp).toInt(),
                    (4 * dp).toInt(),
                )
            }

            textCol.addView(title)
            textCol.addView(ext)
            row.addView(textCol)
            row.addView(badge)
            container.addView(row)
        }
    }

    private fun showError(message: String) {
        errorBanner.text = message
        errorBanner.visibility = View.VISIBLE
    }

    private fun hideError() {
        errorBanner.visibility = View.GONE
    }

    override fun onDestroy() {
        ioExecutor.shutdown()
        super.onDestroy()
    }

    companion object {
        const val EXTRA_ERROR = "extra_error"
        private const val REQ_OPEN_FILE = 1001
    }
}
