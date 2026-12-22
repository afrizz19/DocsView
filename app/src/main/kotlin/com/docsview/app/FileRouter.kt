package com.docsview.app

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.OpenableColumns
import android.view.View
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import com.docsview.core.DetectionResult
import com.docsview.core.DocException
import com.docsview.core.ViewerRoute
import com.docsview.core.detectDocumentFormat
import java.io.IOException

data class OpenedFileInfo(
    val uri: Uri,
    val displayName: String,
    val mimeType: String?,
    val sizeBytes: Long,
    val detection: DetectionResult,
)

object FileRouter {
    const val EXTRA_FILE_NAME = "extra_file_name"
    const val EXTRA_MIME_TYPE = "extra_mime_type"
    const val EXTRA_SIZE_BYTES = "extra_size_bytes"
    const val EXTRA_FORMAT_LABEL = "extra_format_label"
    const val EXTRA_LANGUAGE = "extra_language"
    const val EXTRA_ROUTE = "extra_route"
    const val EXTRA_PLANNED_PHASE = "extra_planned_phase"
    const val EXTRA_REASON = "extra_reason"

    private const val HEADER_PEEK_BYTES = 8192

    fun inspect(context: Context, uri: Uri, intentMimeType: String?): OpenedFileInfo {
        val resolver = context.contentResolver
        var displayName = uri.lastPathSegment?.substringAfterLast('/') ?: "Document"
        var sizeBytes = -1L

        try {
            resolver.query(
                uri,
                arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val nameIdx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (nameIdx >= 0 && !cursor.isNull(nameIdx)) {
                        displayName = cursor.getString(nameIdx)
                    }
                    val sizeIdx = cursor.getColumnIndex(OpenableColumns.SIZE)
                    if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) {
                        sizeBytes = cursor.getLong(sizeIdx)
                    }
                }
            }
        } catch (_: SecurityException) {
            // Fall through; openInputStream below will surface a clear error if unreadable.
        } catch (_: IllegalArgumentException) {
            // Some providers omit OpenableColumns metadata.
        }

        val mimeType = try {
            resolver.getType(uri)
        } catch (_: Exception) {
            null
        } ?: intentMimeType

        val header = readHeaderBytes(context, uri)
        val detection = detectDocumentFormat(displayName, mimeType, header)
        return OpenedFileInfo(
            uri = uri,
            displayName = displayName,
            mimeType = mimeType,
            sizeBytes = sizeBytes,
            detection = detection,
        )
    }

    internal fun readHeaderBytes(
        context: Context,
        uri: Uri,
        maxBytes: Int = HEADER_PEEK_BYTES,
    ): ByteArray {
        val stream = context.contentResolver.openInputStream(uri)
            ?: throw IOException("Provider returned no readable stream for this file.")
        stream.use { input ->
            val buffer = ByteArray(maxBytes)
            var total = 0
            while (total < maxBytes) {
                val read = input.read(buffer, total, maxBytes - total)
                if (read <= 0) break
                total += read
            }
            return if (total == buffer.size) buffer else buffer.copyOf(total)
        }
    }

    fun buildViewerIntent(context: Context, info: OpenedFileInfo): Intent {
        val target = when (info.detection.route) {
            ViewerRoute.PDF -> PdfViewerActivity::class.java
            ViewerRoute.TEXT -> TextViewerActivity::class.java
            ViewerRoute.SPREADSHEET -> SpreadsheetViewerActivity::class.java
            ViewerRoute.DOCUMENT -> RichDocViewerActivity::class.java
            ViewerRoute.SLIDES -> SlidesViewerActivity::class.java
            ViewerRoute.BOOK -> EpubViewerActivity::class.java
            ViewerRoute.UNSUPPORTED -> UnsupportedViewerActivity::class.java
        }

        return Intent(context, target).apply {
            data = info.uri
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            putExtra(EXTRA_FILE_NAME, info.displayName)
            putExtra(EXTRA_MIME_TYPE, info.mimeType)
            putExtra(EXTRA_SIZE_BYTES, info.sizeBytes)
            putExtra(EXTRA_FORMAT_LABEL, info.detection.displayLabel)
            putExtra(EXTRA_LANGUAGE, info.detection.language)
            putExtra(EXTRA_ROUTE, info.detection.route.name)
            putExtra(EXTRA_PLANNED_PHASE, info.detection.plannedPhase)
            putExtra(EXTRA_REASON, info.detection.reason)
        }
    }

    fun formatBytes(sizeBytes: Long): String {
        if (sizeBytes < 0) return "Unknown size"
        if (sizeBytes < 1024) return "$sizeBytes B"
        val kb = sizeBytes / 1024.0
        if (kb < 1024) return "%.1f KB".format(kb)
        val mb = kb / 1024.0
        if (mb < 1024) return "%.2f MB".format(mb)
        return "%.2f GB".format(mb / 1024.0)
    }

    fun formatError(t: Throwable, fallback: String): String = when (t) {
        is DocException.DamagedFile -> t.detail
        is DocException.Io -> t.detail
        is DocException.UnsupportedFormat -> t.detail
        is DocException.NotImplementedYet -> "Support for this format is planned for ${t.phase}."
        is DocException.Internal -> t.detail
        else -> t.message?.takeIf { it.isNotBlank() } ?: fallback
    }

    /**
     * Keeps headers and bottom floating pills clear of system bars and display cutouts
     * on Android 15/16/17 mandatory edge-to-edge mode without extra libraries.
     */
    fun applySystemBarInsets(
        root: View,
        topBar: View? = null,
        bottomPadded: View? = null,
        bottomMarginView: View? = null,
    ) {
        val origTopPad = topBar?.paddingTop ?: 0
        val origRootPadLeft = root.paddingLeft
        val origRootPadRight = root.paddingRight
        val origRootPadTop = root.paddingTop
        val origRootPadBottom = root.paddingBottom
        val origBottomPad = bottomPadded?.paddingBottom ?: 0
        val origBottomMargin = (bottomMarginView?.layoutParams as? android.view.ViewGroup.MarginLayoutParams)?.bottomMargin ?: 0

        ViewCompat.setOnApplyWindowInsetsListener(root) { _, insets ->
            val bars = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout(),
            )
            if (topBar != null) {
                topBar.setPadding(
                    topBar.paddingLeft,
                    origTopPad + bars.top,
                    topBar.paddingRight,
                    topBar.paddingBottom,
                )
                root.setPadding(origRootPadLeft + bars.left, origRootPadTop, origRootPadRight + bars.right, origRootPadBottom)
            } else {
                root.setPadding(
                    origRootPadLeft + bars.left,
                    origRootPadTop + bars.top,
                    origRootPadRight + bars.right,
                    origRootPadBottom + bars.bottom,
                )
            }
            if (bottomPadded != null) {
                bottomPadded.setPadding(
                    bottomPadded.paddingLeft,
                    bottomPadded.paddingTop,
                    bottomPadded.paddingRight,
                    origBottomPad + bars.bottom,
                )
            }
            if (bottomMarginView != null) {
                val lp = bottomMarginView.layoutParams as? android.view.ViewGroup.MarginLayoutParams
                if (lp != null) {
                    lp.bottomMargin = origBottomMargin + bars.bottom
                    bottomMarginView.layoutParams = lp
                }
            }
            insets
        }
        ViewCompat.requestApplyInsets(root)
    }
}
