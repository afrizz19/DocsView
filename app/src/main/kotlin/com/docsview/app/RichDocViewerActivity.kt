package com.docsview.app

import android.app.Activity
import android.app.AlertDialog
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Typeface
import android.os.Bundle
import android.text.InputType
import android.util.LruCache
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import androidx.recyclerview.widget.LinearLayoutManager
import androidx.recyclerview.widget.RecyclerView
import com.docsview.core.ContentBlock
import com.docsview.core.DocMetadata
import com.docsview.core.DocSession
import com.docsview.core.DocWindow
import com.docsview.core.TextStyle
import java.util.concurrent.Executors
import kotlin.math.max

/**
 * Windowed viewer for rich flow documents: DOCX, ODT, legacy DOC, and RTF.
 * Renders ContentBlock::{Text, Table, Image, Page} using ContentRenderer with
 * memory-safe sampled bitmap decoding and scroll position persistence.
 */
class RichDocViewerActivity : Activity() {
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var session: DocSession? = null
    private var metadata: DocMetadata? = null
    private var baseTextSizeSp = 15f
    private var fileUriString: String? = null
    private var initialSavedPos = 0L
    private var docReady = false

    private lateinit var bitmapCache: LruCache<Int, Bitmap>
    private lateinit var titleView: TextView
    private lateinit var subtitleView: TextView
    private lateinit var warningBanner: TextView
    private lateinit var loadingSpinner: ProgressBar
    private lateinit var errorView: TextView
    private lateinit var sectionPill: TextView
    private lateinit var fontSmallerButton: TextView
    private lateinit var fontLargerButton: TextView
    private lateinit var recyclerView: RecyclerView
    private lateinit var adapter: RichBlockAdapter

    override fun onCreate(savedInstanceState: Bundle?) {
        RecentFilesStore.applyLegacyThemeIfNeeded(this)
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_rich_doc)

        fileUriString = intent.data?.toString()
        initialSavedPos = fileUriString?.let { RecentFilesStore.getLastPosition(this, it) } ?: 0L

        val cacheKb = ((Runtime.getRuntime().maxMemory() / 1024L) / 10L)
            .coerceIn(8_192L, 32_768L)
            .toInt()
        bitmapCache = object : LruCache<Int, Bitmap>(cacheKb) {
            override fun sizeOf(key: Int, value: Bitmap): Int =
                (value.allocationByteCount / 1024).coerceAtLeast(1)
        }

        titleView = findViewById(R.id.docTitle)
        subtitleView = findViewById(R.id.docSubtitle)
        warningBanner = findViewById(R.id.warningBanner)
        loadingSpinner = findViewById(R.id.docLoading)
        errorView = findViewById(R.id.docError)
        sectionPill = findViewById(R.id.sectionPill)
        recyclerView = findViewById(R.id.docContentList)

        FileRouter.applySystemBarInsets(
            root = findViewById(R.id.richDocRoot),
            topBar = findViewById(R.id.topBar),
            bottomPadded = recyclerView,
            bottomMarginView = sectionPill,
        )

        titleView.text = intent.getStringExtra(FileRouter.EXTRA_FILE_NAME) ?: "Document"
        fontSmallerButton = findViewById(R.id.fontSmallerButton)
        fontLargerButton = findViewById(R.id.fontLargerButton)
        findViewById<ImageButton>(R.id.backButton).setOnClickListener { finish() }
        fontSmallerButton.setOnClickListener {
            baseTextSizeSp = (baseTextSizeSp - 1.5f).coerceAtLeast(11f)
            adapter.notifyDataSetChanged()
        }
        fontLargerButton.setOnClickListener {
            baseTextSizeSp = (baseTextSizeSp + 1.5f).coerceAtMost(24f)
            adapter.notifyDataSetChanged()
        }
        sectionPill.setOnClickListener { showJumpDialog() }

        val lm = LinearLayoutManager(this)
        recyclerView.layoutManager = lm
        adapter = RichBlockAdapter()
        recyclerView.adapter = adapter
        recyclerView.addOnScrollListener(object : RecyclerView.OnScrollListener() {
            override fun onScrolled(rv: RecyclerView, dx: Int, dy: Int) {
                updateSectionPill(lm)
            }
        })

        openDocument()
    }

    private fun openDocument() {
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
                val total = meta.totalItems
                val firstWin = if (total > 0uL) {
                    opened.readWindow(0uL, WINDOW_SIZE.toUInt())
                } else {
                    null
                }

                runOnUiThread {
                    if (isDestroyed || isFinishing) {
                        closeSessionAsync(opened)
                        return@runOnUiThread
                    }
                    session = opened
                    metadata = meta
                    docReady = true
                    fileUriString?.let { uriStr ->
                        RecentFilesStore.recordOpen(applicationContext, uriStr, meta.title, meta.displayLabel)
                    }
                    titleView.text = meta.title

                    val sizeLabel = FileRouter.formatBytes(meta.fileSize.toLong())
                    val countLabel = "%,d blocks".format(total.toLong())
                    subtitleView.text = listOf(meta.displayLabel, countLabel, sizeLabel)
                        .filter { it.isNotBlank() }
                        .joinToString(" · ")

                    val warning = when {
                        !meta.warning.isNullOrBlank() -> meta.warning
                        meta.isLossy -> "Approximate layout: original formatting or positioning may differ."
                        else -> "Approximate layout: text, tables, and images shown in reading order."
                    }
                    warningBanner.text = warning
                    warningBanner.visibility = View.VISIBLE

                    loadingSpinner.visibility = View.GONE
                    if (total == 0uL) {
                        showError("This document contains no readable content.")
                        return@runOnUiThread
                    }

                    adapter.attach(opened, total, firstWin)
                    val lm = recyclerView.layoutManager as LinearLayoutManager
                    val restoreIdx = initialSavedPos
                        .coerceIn(0L, (total.toLong() - 1L).coerceAtLeast(0L))
                        .coerceAtMost(Int.MAX_VALUE.toLong())
                        .toInt()
                    if (restoreIdx > 0) {
                        lm.scrollToPositionWithOffset(restoreIdx, 0)
                    }
                    sectionPill.visibility = View.VISIBLE
                    updateSectionPill(lm)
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

    private fun updateSectionPill(lm: LinearLayoutManager) {
        val total = metadata?.totalItems?.toLong() ?: return
        if (total <= 0L) return
        val first = lm.findFirstVisibleItemPosition().coerceAtLeast(0) + 1
        val clamped = first.toLong().coerceAtMost(total)
        sectionPill.text = "Item %,d / %,d".format(clamped, total)
    }

    private fun showJumpDialog() {
        val total = metadata?.totalItems?.toLong() ?: return
        if (total <= 1L) return
        val sections = adapter.discoveredSections()
        if (sections.isNotEmpty()) {
            val labels = Array(sections.size + 1) { idx ->
                if (idx < sections.size) sections[idx].second else "Jump to item number…"
            }
            AlertDialog.Builder(this)
                .setTitle("Jump to section")
                .setItems(labels) { _, which ->
                    if (which < sections.size) {
                        (recyclerView.layoutManager as LinearLayoutManager)
                            .scrollToPositionWithOffset(sections[which].first, 0)
                    } else {
                        showNumberJumpDialog(total)
                    }
                }
                .setNegativeButton("Close", null)
                .show()
        } else {
            showNumberJumpDialog(total)
        }
    }

    private fun showNumberJumpDialog(total: Long) {
        val input = EditText(this).apply {
            inputType = InputType.TYPE_CLASS_NUMBER
            hint = "1 – $total"
        }
        AlertDialog.Builder(this)
            .setTitle("Jump to item")
            .setView(input)
            .setPositiveButton("Go") { _, _ ->
                val target = input.text.toString().toLongOrNull() ?: return@setPositiveButton
                val idx = (target - 1L).coerceIn(0L, (total - 1L).coerceAtMost(Int.MAX_VALUE.toLong())).toInt()
                (recyclerView.layoutManager as LinearLayoutManager).scrollToPositionWithOffset(idx, 0)
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun saveCurrentPosition() {
        if (!docReady) return
        val uriStr = fileUriString ?: return
        val lm = recyclerView.layoutManager as? LinearLayoutManager ?: return
        val firstPos = lm.findFirstVisibleItemPosition().coerceAtLeast(0).toLong()
        RecentFilesStore.updatePosition(
            context = applicationContext,
            uri = uriStr,
            position = firstPos,
            displayName = metadata?.title,
            formatLabel = metadata?.displayLabel,
        )
    }

    private fun showError(msg: String) {
        loadingSpinner.visibility = View.GONE
        warningBanner.visibility = View.GONE
        sectionPill.visibility = View.GONE
        fontSmallerButton.visibility = View.GONE
        fontLargerButton.visibility = View.GONE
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
        saveCurrentPosition()
        super.onPause()
    }

    override fun onDestroy() {
        adapter.clear()
        val toClose = session
        session = null
        closeSessionAsync(toClose)
        ioExecutor.shutdown()
        bitmapCache.evictAll()
        super.onDestroy()
    }

    private inner class RichBlockAdapter : RecyclerView.Adapter<RecyclerView.ViewHolder>() {
        private var activeSession: DocSession? = null
        private var totalItems = 0L
        private val windowCache = LruCache<Long, DocWindow>(MAX_CACHED_WINDOWS)
        private val inFlightWindows = mutableSetOf<Long>()
        private val inFlightImages = mutableSetOf<Int>()
        private val sections = LinkedHashMap<Int, String>()

        fun attach(docSession: DocSession, total: ULong, firstWindow: DocWindow?) {
            activeSession = docSession
            totalItems = total.toLong().coerceAtMost(Int.MAX_VALUE.toLong())
            windowCache.evictAll()
            inFlightWindows.clear()
            inFlightImages.clear()
            sections.clear()
            if (firstWindow != null) {
                windowCache.put(0L, firstWindow)
                recordSections(0L, firstWindow)
            }
            notifyDataSetChanged()
        }

        fun clear() {
            activeSession = null
            windowCache.evictAll()
            inFlightWindows.clear()
            inFlightImages.clear()
            sections.clear()
        }

        fun discoveredSections(): List<Pair<Int, String>> =
            sections.entries.sortedBy { it.key }.take(MAX_SECTION_ENTRIES).map { it.key to it.value }

        override fun getItemCount(): Int = totalItems.toInt()

        override fun getItemViewType(position: Int): Int = when (val block = getBlock(position)) {
            is ContentBlock.Table -> VIEW_TABLE
            is ContentBlock.Image -> VIEW_IMAGE
            is ContentBlock.Page -> VIEW_PAGE
            is ContentBlock.Text -> if (block.style == TextStyle.RULE) VIEW_RULE else VIEW_TEXT
            null -> VIEW_TEXT
        }

        override fun onCreateViewHolder(parent: ViewGroup, viewType: Int): RecyclerView.ViewHolder {
            val dp = resources.displayMetrics.density
            return when (viewType) {
                VIEW_RULE -> {
                    val container = LinearLayout(this@RichDocViewerActivity).apply {
                        layoutParams = RecyclerView.LayoutParams(
                            RecyclerView.LayoutParams.MATCH_PARENT,
                            RecyclerView.LayoutParams.WRAP_CONTENT,
                        )
                        setPadding((18 * dp).toInt(), (10 * dp).toInt(), (18 * dp).toInt(), (10 * dp).toInt())
                    }
                    val line = View(this@RichDocViewerActivity).apply {
                        setBackgroundColor(getColor(R.color.divider))
                        layoutParams = LinearLayout.LayoutParams(
                            LinearLayout.LayoutParams.MATCH_PARENT,
                            (1 * dp).toInt().coerceAtLeast(1),
                        )
                    }
                    container.addView(line)
                    RuleHolder(container)
                }
                VIEW_TABLE -> {
                    val container = LinearLayout(this@RichDocViewerActivity).apply {
                        orientation = LinearLayout.VERTICAL
                        layoutParams = RecyclerView.LayoutParams(
                            RecyclerView.LayoutParams.MATCH_PARENT,
                            RecyclerView.LayoutParams.WRAP_CONTENT,
                        )
                    }
                    TableHolder(container)
                }
                VIEW_IMAGE -> {
                    val container = LinearLayout(this@RichDocViewerActivity).apply {
                        orientation = LinearLayout.VERTICAL
                        gravity = Gravity.CENTER_HORIZONTAL
                        layoutParams = RecyclerView.LayoutParams(
                            RecyclerView.LayoutParams.MATCH_PARENT,
                            RecyclerView.LayoutParams.WRAP_CONTENT,
                        )
                        setPadding((16 * dp).toInt(), (8 * dp).toInt(), (16 * dp).toInt(), (8 * dp).toInt())
                    }
                    val image = ImageView(this@RichDocViewerActivity).apply {
                        adjustViewBounds = true
                        scaleType = ImageView.ScaleType.FIT_CENTER
                        maxHeight = (480 * dp).toInt()
                        layoutParams = LinearLayout.LayoutParams(
                            LinearLayout.LayoutParams.WRAP_CONTENT,
                            LinearLayout.LayoutParams.WRAP_CONTENT,
                        ).apply {
                            gravity = Gravity.CENTER_HORIZONTAL
                        }
                    }
                    val caption = TextView(this@RichDocViewerActivity).apply {
                        textSize = 12f
                        gravity = Gravity.CENTER
                        setTextColor(getColor(R.color.text_secondary))
                        setPadding(0, (4 * dp).toInt(), 0, 0)
                        visibility = View.GONE
                    }
                    container.addView(image)
                    container.addView(caption)
                    ImageHolder(container, image, caption)
                }
                VIEW_PAGE -> {
                    val tv = TextView(this@RichDocViewerActivity).apply {
                        textSize = 12f
                        setTypeface(null, Typeface.BOLD)
                        setTextColor(getColor(R.color.accent))
                        setBackgroundColor(getColor(R.color.accent_soft))
                        setPadding((16 * dp).toInt(), (6 * dp).toInt(), (16 * dp).toInt(), (6 * dp).toInt())
                        layoutParams = RecyclerView.LayoutParams(
                            RecyclerView.LayoutParams.MATCH_PARENT,
                            RecyclerView.LayoutParams.WRAP_CONTENT,
                        ).apply {
                            topMargin = (10 * dp).toInt()
                            bottomMargin = (4 * dp).toInt()
                        }
                    }
                    PageHolder(tv)
                }
                else -> {
                    val tv = TextView(this@RichDocViewerActivity).apply {
                        layoutParams = RecyclerView.LayoutParams(
                            RecyclerView.LayoutParams.MATCH_PARENT,
                            RecyclerView.LayoutParams.WRAP_CONTENT,
                        )
                        setLineSpacing(0f, 1.25f)
                        setTextIsSelectable(false)
                    }
                    TextHolder(tv)
                }
            }
        }

        override fun onBindViewHolder(holder: RecyclerView.ViewHolder, position: Int) {
            val block = getBlock(position)
            prefetchWindow(position.toLong() / WINDOW_SIZE)
            val dp = resources.displayMetrics.density

            when (holder) {
                is RuleHolder -> Unit
                is PageHolder -> {
                    val label = if (block is ContentBlock.Page) {
                        block.title?.takeIf { it.isNotBlank() } ?: "Page ${block.index + 1u}"
                    } else {
                        ""
                    }
                    holder.label.text = label
                }
                is TableHolder -> {
                    holder.container.removeAllViews()
                    if (block is ContentBlock.Table) {
                        holder.container.addView(
                            ContentRenderer.buildTableView(
                                this@RichDocViewerActivity,
                                block.headers,
                                block.rows,
                                baseTextSizeSp,
                            ),
                        )
                    }
                }
                is ImageHolder -> {
                    holder.image.tag = position
                    holder.image.setImageDrawable(null)
                    if (block is ContentBlock.Image) {
                        val altText = block.alt?.takeIf { it.isNotBlank() }
                        val cached = bitmapCache.get(position)
                        if (cached != null && !cached.isRecycled) {
                            val maxW = (resources.displayMetrics.widthPixels - (32 * dp).toInt()).coerceAtLeast(1)
                            applyImageSize(holder.image, cached, maxW)
                            holder.image.visibility = View.VISIBLE
                            holder.image.setImageBitmap(cached)
                            holder.caption.visibility = if (altText != null) View.VISIBLE else View.GONE
                            holder.caption.text = altText.orEmpty()
                        } else {
                            holder.caption.visibility = View.VISIBLE
                            holder.caption.text = altText ?: "Loading image…"
                            requestImageDecode(position, block.data, holder, altText)
                        }
                    } else {
                        holder.caption.visibility = View.GONE
                    }
                }
                is TextHolder -> {
                    val tv = holder.body
                    if (block is ContentBlock.Text) {
                        val isHeading = block.style == TextStyle.HEADING
                        val isQuote = block.style == TextStyle.QUOTE
                        val isCode = block.style == TextStyle.CODE
                        val isList = block.style == TextStyle.LIST_ITEM

                        tv.setBackgroundColor(
                            when {
                                isCode -> getColor(R.color.bg_code)
                                isQuote -> getColor(R.color.bg_chip)
                                else -> 0
                            },
                        )
                        val padStart = when {
                            isList -> (30 * dp).toInt()
                            isQuote -> (24 * dp).toInt()
                            else -> (18 * dp).toInt()
                        }
                        val padTop = when {
                            isHeading -> (12 * dp).toInt()
                            isCode -> (2 * dp).toInt()
                            else -> (3 * dp).toInt()
                        }
                        val padBottom = when {
                            isHeading -> (4 * dp).toInt()
                            isCode -> (2 * dp).toInt()
                            else -> (4 * dp).toInt()
                        }
                        tv.setPadding(padStart, padTop, (18 * dp).toInt(), padBottom)

                        tv.typeface = if (isCode) Typeface.MONOSPACE else Typeface.SANS_SERIF
                        tv.textSize = when {
                            isHeading -> baseTextSizeSp + when (block.headingLevel.toInt()) {
                                1 -> 9f
                                2 -> 6f
                                3 -> 3.5f
                                4 -> 2f
                                else -> 1f
                            }
                            isCode -> (baseTextSizeSp - 1.5f).coerceAtLeast(10f)
                            else -> baseTextSizeSp
                        }
                        tv.setTypeface(tv.typeface, if (isHeading) Typeface.BOLD else Typeface.NORMAL)
                        tv.setTextColor(
                            getColor(if (isQuote) R.color.text_secondary else R.color.text_primary),
                        )

                        val rendered = ContentRenderer.buildSpannable(
                            this@RichDocViewerActivity,
                            block.text,
                            block.spans,
                        )
                        tv.text = if (isList && !startsWithBullet(block.text)) {
                            "•  $rendered"
                        } else {
                            rendered
                        }
                    } else {
                        tv.setBackgroundColor(0)
                        tv.text = ""
                    }
                }
            }
        }

        private fun requestImageDecode(
            position: Int,
            bytes: ByteArray,
            holder: ImageHolder,
            altText: String?,
        ) {
            synchronized(inFlightImages) {
                if (!inFlightImages.add(position)) return
            }
            val dp = resources.displayMetrics.density
            val maxW = (resources.displayMetrics.widthPixels - (32 * dp).toInt()).coerceIn(240, 1600)
            val maxH = (900 * dp).toInt().coerceIn(320, 1800)

            ioExecutor.execute {
                val bmp = decodeSampledBitmap(bytes, maxW, maxH)
                runOnUiThread {
                    synchronized(inFlightImages) { inFlightImages.remove(position) }
                    if (isDestroyed || isFinishing) {
                        bmp?.recycle()
                        return@runOnUiThread
                    }
                    if (bmp != null) {
                        bitmapCache.put(position, bmp)
                        if (holder.image.tag == position) {
                            applyImageSize(holder.image, bmp, maxW)
                            holder.image.visibility = View.VISIBLE
                            holder.image.setImageBitmap(bmp)
                            holder.caption.visibility = if (altText != null) View.VISIBLE else View.GONE
                            holder.caption.text = altText.orEmpty()
                        } else {
                            notifyItemChanged(position)
                        }
                    } else if (holder.image.tag == position) {
                        holder.image.visibility = View.GONE
                        holder.caption.visibility = View.VISIBLE
                        holder.caption.text = altText ?: "[Image unavailable]"
                    }
                }
            }
        }

        private fun getBlock(position: Int): ContentBlock? {
            val winIdx = position.toLong() / WINDOW_SIZE
            val win = windowCache.get(winIdx)
            if (win != null) {
                return win.blocks.getOrNull((position.toLong() - winIdx * WINDOW_SIZE).toInt())
            }
            requestWindow(winIdx)
            return null
        }

        private fun prefetchWindow(currentWin: Long) {
            if (currentWin > 0 && windowCache.get(currentWin - 1) == null) {
                requestWindow(currentWin - 1)
            }
            val nextStart = (currentWin + 1) * WINDOW_SIZE
            if (nextStart < totalItems && windowCache.get(currentWin + 1) == null) {
                requestWindow(currentWin + 1)
            }
        }

        private fun requestWindow(winIdx: Long) {
            val doc = activeSession ?: return
            synchronized(inFlightWindows) {
                if (!inFlightWindows.add(winIdx)) return
            }
            val start = winIdx * WINDOW_SIZE
            ioExecutor.execute {
                val loaded = try {
                    doc.readWindow(start.toULong(), WINDOW_SIZE.toUInt())
                } catch (_: Throwable) {
                    null
                }
                runOnUiThread {
                    synchronized(inFlightWindows) { inFlightWindows.remove(winIdx) }
                    if (isDestroyed || isFinishing || activeSession !== doc) return@runOnUiThread
                    if (loaded != null) {
                        windowCache.put(winIdx, loaded)
                        recordSections(start, loaded)
                        val itemCount = loaded.blocks.size.coerceAtMost((totalItems - start).toInt())
                        if (itemCount > 0) notifyItemRangeChanged(start.toInt(), itemCount)
                    }
                }
            }
        }

        private fun recordSections(startIndex: Long, window: DocWindow) {
            if (sections.size >= MAX_SECTION_ENTRIES) return
            window.blocks.forEachIndexed { offset, block ->
                val absIdx = (startIndex + offset).toInt()
                when (block) {
                    is ContentBlock.Text -> if (block.style == TextStyle.HEADING && block.text.isNotBlank()) {
                        sections.putIfAbsent(absIdx, block.text.trim().take(60))
                    }
                    is ContentBlock.Page -> {
                        val title = block.title?.takeIf { it.isNotBlank() } ?: "Page ${block.index + 1u}"
                        sections.putIfAbsent(absIdx, title.take(60))
                    }
                    else -> Unit
                }
            }
        }
    }

    private class TextHolder(val body: TextView) : RecyclerView.ViewHolder(body)
    private class RuleHolder(view: View) : RecyclerView.ViewHolder(view)
    private class PageHolder(val label: TextView) : RecyclerView.ViewHolder(label)
    private class TableHolder(val container: LinearLayout) : RecyclerView.ViewHolder(container)
    private class ImageHolder(
        view: View,
        val image: ImageView,
        val caption: TextView,
    ) : RecyclerView.ViewHolder(view)

    companion object {
        private const val WINDOW_SIZE = 48L
        private const val MAX_CACHED_WINDOWS = 12
        private const val MAX_SECTION_ENTRIES = 80
        private const val VIEW_TEXT = 0
        private const val VIEW_RULE = 1
        private const val VIEW_TABLE = 2
        private const val VIEW_IMAGE = 3
        private const val VIEW_PAGE = 4

        internal fun startsWithBullet(text: String): Boolean {
            val trimmed = text.trimStart()
            if (trimmed.isEmpty()) return false
            val first = trimmed[0]
            if (first == '•' || first == '-' || first == '*' || first == '–' || first == '—') return true
            return trimmed.length >= 2 && first.isDigit() &&
                (trimmed.indexOf('.').let { it in 1..3 } || trimmed.indexOf(')').let { it in 1..3 })
        }

        internal fun applyImageSize(imageView: ImageView, bitmap: Bitmap, maxWidthPx: Int) {
            val density = imageView.resources.displayMetrics.density
            val targetW = (bitmap.width * density).toInt().coerceIn(1, maxWidthPx.coerceAtLeast(1))
            val lp = (imageView.layoutParams as? LinearLayout.LayoutParams)
                ?: LinearLayout.LayoutParams(targetW, LinearLayout.LayoutParams.WRAP_CONTENT)
            lp.width = targetW
            lp.height = LinearLayout.LayoutParams.WRAP_CONTENT
            lp.gravity = Gravity.CENTER_HORIZONTAL
            imageView.layoutParams = lp
        }

        internal fun decodeSampledBitmap(bytes: ByteArray, reqWidth: Int, reqHeight: Int): Bitmap? {
            if (bytes.isEmpty() || bytes.size > 12 * 1024 * 1024) return null
            return try {
                val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
                BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
                val outW = bounds.outWidth
                val outH = bounds.outHeight
                if (outW <= 0 || outH <= 0) return null

                var sample = 1
                while ((outW / sample) > reqWidth * 2 || (outH / sample) > reqHeight * 2) {
                    sample *= 2
                }
                while (max(outW / sample, outH / sample) > 2048) {
                    sample *= 2
                }

                val opts = BitmapFactory.Options().apply {
                    inSampleSize = sample
                    inPreferredConfig = Bitmap.Config.ARGB_8888
                }
                BitmapFactory.decodeByteArray(bytes, 0, bytes.size, opts)
            } catch (_: OutOfMemoryError) {
                null
            } catch (_: Throwable) {
                null
            }
        }
    }
}
