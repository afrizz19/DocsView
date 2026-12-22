package com.docsview.app

import android.annotation.SuppressLint
import android.app.Activity
import android.app.AlertDialog
import android.net.Uri
import android.os.Bundle
import android.view.View
import android.view.ViewGroup
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.ImageButton
import android.widget.ProgressBar
import android.widget.TextView
import com.docsview.core.DocMetadata
import com.docsview.core.DocSession
import com.docsview.core.EpubChapter
import java.io.ByteArrayInputStream
import java.net.URLDecoder
import java.util.concurrent.Executors

/**
 * Strictly offline EPUB reader.
 * WebView disables JS, file/content access, storage, and all network loads,
 * never navigates externally, and serves archive-local resources exclusively
 * from synthetic origin https://epub.local/ via DocSession.readEpubResource().
 */
class EpubViewerActivity : Activity() {
    private val ioExecutor = Executors.newSingleThreadExecutor()
    @Volatile private var session: DocSession? = null
    private var metadata: DocMetadata? = null
    private var chapters: List<EpubChapter> = emptyList()
    private var currentChapter = 0
    private var currentRawHtml: String? = null
    private var fontSizePx = 16
    private var fileUriString: String? = null
    private var initialSavedChapter = 0
    private var ready = false

    private lateinit var titleView: TextView
    private lateinit var subtitleView: TextView
    private lateinit var warningBanner: TextView
    private lateinit var webView: WebView
    private lateinit var loadingView: ProgressBar
    private lateinit var errorView: TextView
    private lateinit var fontSmallerButton: TextView
    private lateinit var fontLargerButton: TextView
    private lateinit var chaptersButton: ImageButton
    private lateinit var bottomNavDivider: View
    private lateinit var bottomNav: View
    private lateinit var prevButton: ImageButton
    private lateinit var nextButton: ImageButton
    private lateinit var chapterPill: TextView

    override fun onCreate(savedInstanceState: Bundle?) {
        RecentFilesStore.applyLegacyThemeIfNeeded(this)
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_epub)

        fileUriString = intent.data?.toString()
        initialSavedChapter = fileUriString?.let {
            RecentFilesStore.getLastPosition(this, it).coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
        } ?: 0

        titleView = findViewById(R.id.epubTitle)
        subtitleView = findViewById(R.id.epubSubtitle)
        warningBanner = findViewById(R.id.warningBanner)
        webView = findViewById(R.id.epubWebView)
        loadingView = findViewById(R.id.epubLoading)
        errorView = findViewById(R.id.epubError)
        fontSmallerButton = findViewById(R.id.fontSmallerButton)
        fontLargerButton = findViewById(R.id.fontLargerButton)
        chaptersButton = findViewById(R.id.chaptersButton)
        bottomNavDivider = findViewById(R.id.bottomNavDivider)
        bottomNav = findViewById(R.id.bottomNav)
        prevButton = findViewById(R.id.prevChapterButton)
        nextButton = findViewById(R.id.nextChapterButton)
        chapterPill = findViewById(R.id.chapterPill)

        FileRouter.applySystemBarInsets(
            root = findViewById(R.id.epubRoot),
            topBar = findViewById(R.id.topBar),
            bottomPadded = bottomNav,
        )

        titleView.text = intent.getStringExtra(FileRouter.EXTRA_FILE_NAME) ?: "EPUB Book"
        findViewById<ImageButton>(R.id.backButton).setOnClickListener { finish() }
        chaptersButton.setOnClickListener { showChapterDialog() }
        chapterPill.setOnClickListener { showChapterDialog() }
        prevButton.setOnClickListener { openChapter(currentChapter - 1) }
        nextButton.setOnClickListener { openChapter(currentChapter + 1) }
        fontSmallerButton.setOnClickListener {
            fontSizePx = (fontSizePx - 2).coerceAtLeast(12)
            renderCurrentChapter()
        }
        fontLargerButton.setOnClickListener {
            fontSizePx = (fontSizePx + 2).coerceAtMost(28)
            renderCurrentChapter()
        }

        configureHardenedWebView()
        updateNavButtons()
        openBook()
    }

    @SuppressLint("SetJavaScriptEnabled")
    @Suppress("DEPRECATION")
    private fun configureHardenedWebView() {
        val dark = RecentFilesStore.isDarkTheme(this)
        webView.setBackgroundColor(if (dark) 0xFF141413.toInt() else 0xFFF7F6F2.toInt())

        webView.settings.apply {
            javaScriptEnabled = false
            allowFileAccess = false
            allowContentAccess = false
            allowFileAccessFromFileURLs = false
            allowUniversalAccessFromFileURLs = false
            blockNetworkLoads = true
            // Keep false so synthetic https://epub.local/ images load via shouldInterceptRequest;
            // all non-epub.local hosts are 403-blocked below, blockNetworkLoads stays true,
            // CSP restricts img-src to https://epub.local, and epub.rs strips remote <img> tags.
            blockNetworkImage = false
            domStorageEnabled = false
            databaseEnabled = false
            setSupportMultipleWindows(false)
            javaScriptCanOpenWindowsAutomatically = false
            cacheMode = WebSettings.LOAD_NO_CACHE
            mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
            loadsImagesAutomatically = true
            setSupportZoom(true)
            builtInZoomControls = true
            displayZoomControls = false
        }

        webView.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(
                view: WebView?,
                request: WebResourceRequest?,
            ): Boolean {
                // Strictly block all link navigation, external URLs, and arbitrary intents.
                return true
            }

            @Deprecated("Deprecated in Java")
            override fun shouldOverrideUrlLoading(view: WebView?, url: String?): Boolean {
                return true
            }

            override fun shouldInterceptRequest(
                view: WebView?,
                request: WebResourceRequest?,
            ): WebResourceResponse? {
                val uri = request?.url ?: return emptyResponse(403, "Forbidden")
                // loadDataWithBaseURL() fetches the caller-supplied HTML as a main-frame data:text/html URL;
                // returning null lets WebView render it directly while still blocking all subresource/other URLs.
                if (request.isForMainFrame && isAllowedMainFrameUri(uri)) {
                    return null
                }
                return serveLocalEpubResource(uri)
            }
        }
    }

    private fun serveLocalEpubResource(uri: Uri): WebResourceResponse {
        val scheme = uri.scheme ?: return emptyResponse(403, "Forbidden")
        val host = uri.host ?: return emptyResponse(403, "Forbidden")
        if (!scheme.equals("https", ignoreCase = true) ||
            !host.equals(EPUB_HOST, ignoreCase = true) ||
            uri.port != -1 ||
            uri.userInfo != null
        ) {
            return emptyResponse(403, "Blocked")
        }

        val rawPath = uri.encodedPath?.removePrefix("/") ?: return emptyResponse(404, "Not Found")
        val safePath = sanitizeRelativePath(rawPath) ?: return emptyResponse(403, "Blocked")
        val doc = session ?: return emptyResponse(404, "Closed")

        return try {
            val res = doc.readEpubResource(safePath)
            val mime = res.mimeType.ifBlank { "application/octet-stream" }
            val charset = if (isTextMime(mime)) "UTF-8" else null
            val headers = mapOf(
                "Content-Security-Policy" to CSP_HEADER,
                "X-Content-Type-Options" to "nosniff",
            )
            WebResourceResponse(
                mime,
                charset,
                200,
                "OK",
                headers,
                ByteArrayInputStream(res.data),
            )
        } catch (_: Throwable) {
            emptyResponse(404, "Not Found")
        }
    }

    private fun openBook() {
        val uri = intent.data
        if (uri == null) {
            showError(getString(R.string.error_no_uri))
            return
        }
        val fileName = intent.getStringExtra(FileRouter.EXTRA_FILE_NAME)
        val mime = intent.getStringExtra(FileRouter.EXTRA_MIME_TYPE)
        val cachePath = cacheDir.absolutePath

        ioExecutor.execute {
            try {
                val pfd = contentResolver.openFileDescriptor(uri, "r")
                    ?: throw IllegalStateException("Provider did not return a readable file descriptor.")
                val opened = DocSession.openFd(pfd.detachFd(), fileName, mime, cachePath)
                val meta = opened.metadata()
                val chapterList = opened.epubChapters()
                if (chapterList.isEmpty()) {
                    closeSessionAsync(opened)
                    runOnUiThread { showError("This EPUB contains no readable chapters.") }
                    return@execute
                }
                val startIdx = initialSavedChapter.coerceIn(0, chapterList.lastIndex)
                val chapterHtml = opened.readEpubChapter(startIdx.toUInt())

                runOnUiThread {
                    if (isDestroyed || isFinishing) {
                        closeSessionAsync(opened)
                        return@runOnUiThread
                    }
                    session = opened
                    metadata = meta
                    chapters = chapterList
                    currentChapter = startIdx
                    currentRawHtml = chapterHtml
                    ready = true
                    fileUriString?.let { uriStr ->
                        RecentFilesStore.recordOpen(applicationContext, uriStr, meta.title, meta.displayLabel)
                    }

                    titleView.text = meta.title
                    if (!meta.warning.isNullOrBlank()) {
                        warningBanner.text = meta.warning
                        warningBanner.visibility = View.VISIBLE
                    }
                    loadingView.visibility = View.GONE
                    webView.visibility = View.VISIBLE
                    chapterPill.visibility = View.VISIBLE
                    renderCurrentChapter()
                }
            } catch (t: Throwable) {
                runOnUiThread {
                    if (!isDestroyed && !isFinishing) {
                        showError(FileRouter.formatError(t, getString(R.string.error_open_failed)))
                    }
                }
            }
        }
    }

    private fun openChapter(index: Int) {
        if (!ready || chapters.isEmpty()) return
        val clamped = index.coerceIn(0, chapters.lastIndex)
        if (clamped == currentChapter) return
        val doc = session ?: return
        currentChapter = clamped
        updateNavButtons()
        loadingView.visibility = View.VISIBLE

        ioExecutor.execute {
            try {
                val html = doc.readEpubChapter(clamped.toUInt())
                runOnUiThread {
                    if (isDestroyed || isFinishing || session !== doc || currentChapter != clamped) {
                        return@runOnUiThread
                    }
                    currentRawHtml = html
                    loadingView.visibility = View.GONE
                    errorView.visibility = View.GONE
                    webView.visibility = View.VISIBLE
                    renderCurrentChapter()
                    saveCurrentChapter()
                }
            } catch (t: Throwable) {
                runOnUiThread {
                    if (!isDestroyed && !isFinishing && currentChapter == clamped) {
                        loadingView.visibility = View.GONE
                        showError(FileRouter.formatError(t, "Could not load chapter ${clamped + 1}."))
                    }
                }
            }
        }
    }

    private fun renderCurrentChapter() {
        val raw = currentRawHtml ?: return
        val chapter = chapters.getOrNull(currentChapter) ?: return
        val dark = RecentFilesStore.isDarkTheme(this)
        val wrapped = buildThemedHtml(raw, dark, fontSizePx)
        val baseUrl = buildChapterBaseUrl(chapter.href)

        subtitleView.text = chapter.title.ifBlank { "Chapter ${currentChapter + 1}" }
        chapterPill.text = "${currentChapter + 1} / ${chapters.size} · ${chapter.title.ifBlank { "Chapter ${currentChapter + 1}" }}"
        updateNavButtons()

        webView.loadDataWithBaseURL(baseUrl, wrapped, "text/html", "UTF-8", null)
    }

    private fun updateNavButtons() {
        val canPrev = chapters.isNotEmpty() && currentChapter > 0
        val canNext = chapters.isNotEmpty() && currentChapter < chapters.lastIndex
        prevButton.isEnabled = canPrev
        prevButton.alpha = if (canPrev) 1f else 0.35f
        nextButton.isEnabled = canNext
        nextButton.alpha = if (canNext) 1f else 0.35f
    }

    private fun showChapterDialog() {
        if (chapters.isEmpty()) return
        val items = Array(chapters.size) { idx ->
            val title = chapters[idx].title.ifBlank { "Chapter ${idx + 1}" }
            "${idx + 1}. $title"
        }
        AlertDialog.Builder(this)
            .setTitle("Chapters (${chapters.size})")
            .setSingleChoiceItems(items, currentChapter) { dialog, which ->
                dialog.dismiss()
                openChapter(which)
            }
            .setNegativeButton("Close", null)
            .show()
    }

    private fun saveCurrentChapter() {
        if (!ready) return
        val uriStr = fileUriString ?: return
        RecentFilesStore.updatePosition(
            context = applicationContext,
            uri = uriStr,
            position = currentChapter.toLong(),
            displayName = metadata?.title,
            formatLabel = metadata?.displayLabel,
        )
    }

    private fun showError(msg: String) {
        loadingView.visibility = View.GONE
        webView.visibility = View.GONE
        warningBanner.visibility = View.GONE
        if (!ready) {
            fontSmallerButton.visibility = View.GONE
            fontLargerButton.visibility = View.GONE
            chaptersButton.visibility = View.GONE
            prevButton.visibility = View.GONE
            nextButton.visibility = View.GONE
            chapterPill.visibility = View.GONE
            bottomNavDivider.visibility = View.GONE
            bottomNav.visibility = View.GONE
        }
        errorView.text = msg
        errorView.visibility = View.VISIBLE
    }

    private fun closeSessionAsync(toClose: DocSession?) {
        if (toClose == null) return
        try {
            ioExecutor.execute {
                try {
                    toClose.close()
                } catch (_: Throwable) {
                }
            }
        } catch (_: Throwable) {
            try {
                toClose.close()
            } catch (_: Throwable) {
            }
        }
    }

    override fun onPause() {
        saveCurrentChapter()
        super.onPause()
    }

    override fun onDestroy() {
        try {
            webView.stopLoading()
            webView.loadUrl("about:blank")
            webView.clearHistory()
            webView.clearCache(true)
            (webView.parent as? ViewGroup)?.removeView(webView)
            webView.destroy()
        } catch (_: Throwable) {
        }
        val toClose = session
        session = null
        closeSessionAsync(toClose)
        ioExecutor.shutdown()
        super.onDestroy()
    }

    companion object {
        private const val EPUB_HOST = "epub.local"
        private const val EPUB_ORIGIN = "https://$EPUB_HOST/"
        private const val CSP_HEADER =
            "default-src 'none'; img-src https://epub.local; style-src 'unsafe-inline' https://epub.local; font-src https://epub.local; script-src 'none';"

        private fun isAllowedMainFrameUri(uri: Uri): Boolean {
            if (uri.toString() == "about:blank") return true
            return uri.scheme.equals("data", ignoreCase = true) &&
                uri.schemeSpecificPart?.startsWith("text/html", ignoreCase = true) == true
        }

        private fun emptyResponse(code: Int, reason: String): WebResourceResponse =
            WebResourceResponse(
                "text/plain",
                "UTF-8",
                code,
                reason,
                emptyMap(),
                ByteArrayInputStream(ByteArray(0)),
            )

        private fun isTextMime(mime: String): Boolean {
            val lower = mime.lowercase()
            return lower.startsWith("text/") ||
                lower.contains("xml") ||
                lower.contains("css") ||
                lower.contains("svg")
        }

        internal fun sanitizeRelativePath(rawEncodedPath: String): String? {
            if (rawEncodedPath.isEmpty()) return null
            val decoded = try {
                URLDecoder.decode(rawEncodedPath, "UTF-8")
            } catch (_: Throwable) {
                return null
            }
            if (decoded.isEmpty() ||
                decoded.contains('\u0000') ||
                decoded.contains('\\') ||
                decoded.contains(':') ||
                decoded.startsWith('/')
            ) {
                return null
            }
            val segments = decoded.split('/').filter { it.isNotEmpty() && it != "." }
            if (segments.isEmpty() || segments.any { it == ".." }) return null
            return segments.joinToString("/")
        }

        private fun buildChapterBaseUrl(href: String): String {
            val clean = href.substringBefore('#').substringBefore('?').replace('\\', '/')
            val dir = clean.substringBeforeLast('/', missingDelimiterValue = "")
            val safeDir = if (dir.isEmpty()) null else sanitizeRelativePath(dir)
            return if (safeDir != null) "$EPUB_ORIGIN$safeDir/" else EPUB_ORIGIN
        }

        internal fun buildThemedHtml(rawHtml: String, dark: Boolean, fontSizePx: Int): String {
            val bg = if (dark) "#141413" else "#F7F6F2"
            val surface = if (dark) "#1E1E1B" else "#FFFFFF"
            val fg = if (dark) "#ECEAE3" else "#1C1B18"
            val muted = if (dark) "#A6A296" else "#5E5A50"
            val accent = if (dark) "#6FB5AF" else "#1F5F5B"
            val divider = if (dark) "#302F2A" else "#E0DDD3"

            val headInject = """
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width, initial-scale=1.0">
                <meta http-equiv="Content-Security-Policy" content="$CSP_HEADER">
                <style>
                  html, body {
                    background: $bg;
                    color: $fg;
                    margin: 0;
                    padding: 0;
                    font-family: sans-serif;
                    font-size: ${fontSizePx}px;
                    line-height: 1.62;
                    word-wrap: break-word;
                  }
                  body {
                    max-width: 720px;
                    margin: 0 auto;
                    padding: 18px 20px 42px 20px;
                  }
                  h1, h2, h3, h4, h5, h6 {
                    color: $fg;
                    line-height: 1.3;
                    margin-top: 1.2em;
                    margin-bottom: 0.45em;
                  }
                  p { margin: 0 0 0.85em 0; }
                  a { color: $accent; text-decoration: underline; }
                  blockquote {
                    margin: 0.8em 0;
                    padding: 0.5em 0.9em;
                    border-left: 3px solid $accent;
                    color: $muted;
                    background: $surface;
                  }
                  pre, code {
                    background: $surface;
                    font-family: monospace;
                    font-size: 0.9em;
                  }
                  pre { padding: 10px; overflow-x: auto; border: 1px solid $divider; }
                  img, svg { max-width: 100%; height: auto; display: block; margin: 12px auto; }
                  table {
                    border-collapse: collapse;
                    width: 100%;
                    margin: 12px 0;
                    display: block;
                    overflow-x: auto;
                  }
                  th, td { border: 1px solid $divider; padding: 6px 10px; text-align: left; }
                  hr { border: 0; border-top: 1px solid $divider; margin: 18px 0; }
                </style>
            """.trimIndent()

            val lower = rawHtml.lowercase()
            return if (lower.contains("<html")) {
                val headCloseIdx = lower.indexOf("</head>")
                if (headCloseIdx >= 0) {
                    rawHtml.substring(0, headCloseIdx) + headInject + rawHtml.substring(headCloseIdx)
                } else {
                    "<!DOCTYPE html><html><head>$headInject</head><body>$rawHtml</body></html>"
                }
            } else {
                "<!DOCTYPE html><html><head>$headInject</head><body>$rawHtml</body></html>"
            }
        }
    }
}
