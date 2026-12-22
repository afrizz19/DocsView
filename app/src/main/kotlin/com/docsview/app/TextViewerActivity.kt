package com.docsview.app

import android.app.Activity
import android.app.AlertDialog
import android.graphics.Typeface
import android.os.Bundle
import android.text.InputType
import android.util.LruCache
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.ImageButton
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import androidx.recyclerview.widget.LinearLayoutManager
import androidx.recyclerview.widget.RecyclerView
import com.docsview.core.ContentBlock
import com.docsview.core.DocFormat
import com.docsview.core.DocMetadata
import com.docsview.core.DocSession
import com.docsview.core.DocWindow
import com.docsview.core.TextStyle
import java.util.concurrent.Executors

/**
 * Smooth windowed viewer for TXT, Markdown, and source code files.
 * Only a small LRU cache of Rust-parsed windows lives in JVM memory at any time.
 */
class TextViewerActivity : Activity() {
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var session: DocSession? = null
    private var metadata: DocMetadata? = null
    private var showLineNumbers = false
    private var baseTextSizeSp = 14f
    private var fileUriString: String? = null
    private var initialSavedLine = 0L

    private lateinit var titleView: TextView
    private lateinit var subtitleView: TextView
    private lateinit var warningBanner: TextView
    private lateinit var loadingSpinner: ProgressBar
    private lateinit var errorView: TextView
    private lateinit var positionPill: TextView
    private lateinit var recyclerView: RecyclerView
    private lateinit var adapter: WindowedContentAdapter

    override fun onCreate(savedInstanceState: Bundle?) {
        RecentFilesStore.applyLegacyThemeIfNeeded(this)
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_text_viewer)

        fileUriString = intent.data?.toString()
        initialSavedLine = fileUriString?.let { RecentFilesStore.getLastPosition(this, it) } ?: 0L

        titleView = findViewById(R.id.viewerTitle)
        subtitleView = findViewById(R.id.viewerSubtitle)
        warningBanner = findViewById(R.id.warningBanner)
        loadingSpinner = findViewById(R.id.loadingSpinner)
        errorView = findViewById(R.id.errorView)
        positionPill = findViewById(R.id.positionPill)
        recyclerView = findViewById(R.id.contentList)
        FileRouter.applySystemBarInsets(
            root = findViewById(R.id.textViewerRoot),
            topBar = findViewById(R.id.topBar),
            bottomPadded = recyclerView,
            bottomMarginView = positionPill,
        )

        val initialName = intent.getStringExtra(FileRouter.EXTRA_FILE_NAME) ?: "Document"
        titleView.text = initialName

        findViewById<ImageButton>(R.id.backButton).setOnClickListener { finish() }
        findViewById<ImageButton>(R.id.lineNumButton).setOnClickListener {
            showLineNumbers = !showLineNumbers
            adapter.notifyDataSetChanged()
        }
        findViewById<TextView>(R.id.fontSmallerButton).setOnClickListener {
            baseTextSizeSp = (baseTextSizeSp - 1.5f).coerceAtLeast(10f)
            adapter.notifyDataSetChanged()
        }
        findViewById<TextView>(R.id.fontLargerButton).setOnClickListener {
            baseTextSizeSp = (baseTextSizeSp + 1.5f).coerceAtMost(24f)
            adapter.notifyDataSetChanged()
        }
        positionPill.setOnClickListener { showJumpDialog() }

        val layoutManager = LinearLayoutManager(this)
        recyclerView.layoutManager = layoutManager
        adapter = WindowedContentAdapter()
        recyclerView.adapter = adapter
        recyclerView.addOnScrollListener(object : RecyclerView.OnScrollListener() {
            override fun onScrolled(rv: RecyclerView, dx: Int, dy: Int) {
                updatePositionPill(layoutManager)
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
                // After detachFd(), Rust owns closing the descriptor (including on errors).
                val fd = pfd.detachFd()
                val opened = DocSession.openFd(fd, fileName, mime, cachePath)
                val meta = opened.metadata()
                val firstWindow = if (meta.totalItems > 0uL) {
                    opened.readWindow(0uL, WINDOW_SIZE.toUInt())
                } else {
                    null
                }

                runOnUiThread {
                    if (isDestroyed || isFinishing) {
                        opened.close()
                        return@runOnUiThread
                    }
                    session = opened
                    metadata = meta
                    showLineNumbers = meta.format == DocFormat.CODE
                    titleView.text = meta.title

                    val kindLabel = meta.language ?: meta.displayLabel
                    val encLabel = meta.encoding ?: ""
                    val countLabel = "%,d %s".format(
                        meta.totalItems.toLong(),
                        if (meta.format == DocFormat.MARKDOWN) "items" else "lines",
                    )
                    val sizeLabel = FileRouter.formatBytes(meta.fileSize.toLong())
                    subtitleView.text = listOf(kindLabel, countLabel, encLabel, sizeLabel)
                        .filter { it.isNotBlank() }
                        .joinToString(" · ")

                    if (meta.warning != null) {
                        warningBanner.text = meta.warning
                        warningBanner.visibility = View.VISIBLE
                    }

                    loadingSpinner.visibility = View.GONE
                    if (meta.totalItems == 0uL) {
                        showError("This file is empty.")
                        return@runOnUiThread
                    }

                    adapter.attach(opened, meta.totalItems, firstWindow)
                    positionPill.visibility = View.VISIBLE
                    val lm = recyclerView.layoutManager as LinearLayoutManager
                    val uriKey = fileUriString
                    if (uriKey != null) {
                        RecentFilesStore.recordOpen(this, uriKey, meta.title, kindLabel)
                        val saved = initialSavedLine.coerceIn(0L, (meta.totalItems.toLong() - 1L).coerceAtLeast(0L))
                        if (saved > 0L) {
                            lm.scrollToPositionWithOffset(saved.toInt(), 0)
                        }
                    }
                    updatePositionPill(lm)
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

    private fun updatePositionPill(lm: LinearLayoutManager) {
        val total = metadata?.totalItems?.toLong() ?: return
        if (total <= 0L) return
        val first = lm.findFirstVisibleItemPosition().coerceAtLeast(0) + 1
        positionPill.text = "%,d / %,d".format(first.coerceAtMost(total.toInt()), total)
    }

    private fun showJumpDialog() {
        val total = metadata?.totalItems?.toLong() ?: return
        if (total <= 1L) return
        val input = EditText(this).apply {
            inputType = InputType.TYPE_CLASS_NUMBER
            hint = "1 – $total"
        }
        AlertDialog.Builder(this)
            .setTitle("Jump to line")
            .setView(input)
            .setPositiveButton("Go") { _, _ ->
                val target = input.text.toString().toLongOrNull() ?: return@setPositiveButton
                val idx = (target - 1L).coerceIn(0L, total - 1L).toInt()
                (recyclerView.layoutManager as LinearLayoutManager).scrollToPositionWithOffset(idx, 0)
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun showError(msg: String) {
        loadingSpinner.visibility = View.GONE
        for (id in intArrayOf(R.id.lineNumButton, R.id.fontSmallerButton, R.id.fontLargerButton)) {
            findViewById<View>(id)?.visibility = View.GONE
        }
        positionPill.visibility = View.GONE
        warningBanner.visibility = View.GONE
        errorView.text = msg
        errorView.visibility = View.VISIBLE
    }

    override fun onPause() {
        val uriKey = fileUriString
        val meta = metadata
        if (uriKey != null && meta != null && meta.totalItems > 0uL) {
            val pos = (recyclerView.layoutManager as? LinearLayoutManager)
                ?.findFirstVisibleItemPosition()
                ?.coerceAtLeast(0)
                ?.toLong() ?: 0L
            RecentFilesStore.updatePosition(
                context = this,
                uri = uriKey,
                position = pos,
                displayName = meta.title,
                formatLabel = meta.language ?: meta.displayLabel,
            )
        }
        super.onPause()
    }

    override fun onDestroy() {
        adapter.clear()
        ioExecutor.shutdown()
        session?.close()
        session = null
        super.onDestroy()
    }

    private inner class WindowedContentAdapter : RecyclerView.Adapter<RecyclerView.ViewHolder>() {
        private var activeSession: DocSession? = null
        private var totalItems: Long = 0L
        private val cache = LruCache<Long, DocWindow>(MAX_CACHED_WINDOWS)
        private val inFlight = mutableSetOf<Long>()

        fun attach(docSession: DocSession, total: ULong, firstWindow: DocWindow?) {
            activeSession = docSession
            totalItems = total.toLong().coerceAtMost(Int.MAX_VALUE.toLong())
            cache.evictAll()
            inFlight.clear()
            if (firstWindow != null) {
                cache.put(0L, firstWindow)
            }
            notifyDataSetChanged()
        }

        fun clear() {
            activeSession = null
            cache.evictAll()
            inFlight.clear()
        }

        override fun getItemCount(): Int = totalItems.toInt()

        override fun getItemViewType(position: Int): Int {
            return when (val block = getBlock(position)) {
                is ContentBlock.Table -> VIEW_TABLE
                is ContentBlock.Text -> if (block.style == TextStyle.RULE) VIEW_RULE else VIEW_TEXT
                else -> VIEW_TEXT
            }
        }

        override fun onCreateViewHolder(parent: ViewGroup, viewType: Int): RecyclerView.ViewHolder {
            val dp = resources.displayMetrics.density
            return when (viewType) {
                VIEW_RULE -> {
                    val container = LinearLayout(this@TextViewerActivity).apply {
                        layoutParams = RecyclerView.LayoutParams(
                            RecyclerView.LayoutParams.MATCH_PARENT,
                            RecyclerView.LayoutParams.WRAP_CONTENT,
                        )
                        setPadding((16 * dp).toInt(), (10 * dp).toInt(), (16 * dp).toInt(), (10 * dp).toInt())
                    }
                    val line = View(this@TextViewerActivity).apply {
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
                    val container = LinearLayout(this@TextViewerActivity).apply {
                        orientation = LinearLayout.VERTICAL
                        layoutParams = RecyclerView.LayoutParams(
                            RecyclerView.LayoutParams.MATCH_PARENT,
                            RecyclerView.LayoutParams.WRAP_CONTENT,
                        )
                    }
                    TableHolder(container)
                }
                else -> {
                    val row = LinearLayout(this@TextViewerActivity).apply {
                        orientation = LinearLayout.HORIZONTAL
                        gravity = Gravity.TOP
                        layoutParams = RecyclerView.LayoutParams(
                            RecyclerView.LayoutParams.MATCH_PARENT,
                            RecyclerView.LayoutParams.WRAP_CONTENT,
                        )
                    }
                    val lineNo = TextView(this@TextViewerActivity).apply {
                        typeface = Typeface.MONOSPACE
                        gravity = Gravity.END
                        setTextColor(getColor(R.color.text_line_no))
                        setPadding((6 * dp).toInt(), (1 * dp).toInt(), (10 * dp).toInt(), (1 * dp).toInt())
                    }
                    val body = TextView(this@TextViewerActivity).apply {
                        layoutParams = LinearLayout.LayoutParams(
                            0,
                            LinearLayout.LayoutParams.WRAP_CONTENT,
                            1f,
                        )
                        setTextIsSelectable(false)
                    }
                    row.addView(lineNo)
                    row.addView(body)
                    TextHolder(row, lineNo, body)
                }
            }
        }

        override fun onBindViewHolder(holder: RecyclerView.ViewHolder, position: Int) {
            val block = getBlock(position)
            prefetchWindow(position.toLong() / WINDOW_SIZE)

            val dp = resources.displayMetrics.density
            when (holder) {
                is RuleHolder -> Unit
                is TableHolder -> {
                    holder.container.removeAllViews()
                    if (block is ContentBlock.Table) {
                        holder.container.addView(
                            ContentRenderer.buildTableView(
                                this@TextViewerActivity,
                                block.headers,
                                block.rows,
                                baseTextSizeSp,
                            ),
                        )
                    }
                }
                is TextHolder -> {
                    if (block is ContentBlock.Text) {
                        val isCode = block.style == TextStyle.CODE
                        val isHeading = block.style == TextStyle.HEADING
                        val isQuote = block.style == TextStyle.QUOTE

                        holder.row.setBackgroundColor(
                            when {
                                isCode -> getColor(R.color.bg_code)
                                isQuote -> getColor(R.color.bg_chip)
                                else -> 0
                            },
                        )

                        val padV = when {
                            isHeading -> (8 * dp).toInt()
                            isCode -> (1 * dp).toInt()
                            else -> (2 * dp).toInt()
                        }
                        val padStart = when {
                            isQuote -> (22 * dp).toInt()
                            showLineNumbers && block.lineNumber != null -> (2 * dp).toInt()
                            else -> (16 * dp).toInt()
                        }
                        holder.row.setPadding(padStart, padV, (16 * dp).toInt(), padV)

                        if (showLineNumbers && block.lineNumber != null && !isHeading) {
                            holder.lineNo.visibility = View.VISIBLE
                            val widthDp = when {
                                totalItems >= 1_000_000 -> 64
                                totalItems >= 100_000 -> 56
                                totalItems >= 10_000 -> 48
                                else -> 40
                            }
                            holder.lineNo.minWidth = (widthDp * dp).toInt()
                            holder.lineNo.textSize = (baseTextSizeSp - 2.5f).coerceAtLeast(9f)
                            holder.lineNo.text = block.lineNumber.toString()
                        } else {
                            holder.lineNo.visibility = View.GONE
                        }

                        holder.body.typeface = if (isCode) Typeface.MONOSPACE else Typeface.SANS_SERIF
                        holder.body.textSize = when {
                            isHeading -> baseTextSizeSp + when (block.headingLevel.toInt()) {
                                1 -> 10f
                                2 -> 7f
                                3 -> 4f
                                4 -> 2f
                                else -> 1f
                            }
                            isCode -> (baseTextSizeSp - 1.5f).coerceAtLeast(10f)
                            else -> baseTextSizeSp
                        }
                        holder.body.setTypeface(
                            holder.body.typeface,
                            if (isHeading) Typeface.BOLD else Typeface.NORMAL,
                        )
                        holder.body.setTextColor(
                            getColor(if (isQuote) R.color.text_secondary else R.color.text_primary),
                        )
                        holder.body.text = ContentRenderer.buildSpannable(
                            this@TextViewerActivity,
                            block.text,
                            block.spans,
                        )
                    } else {
                        holder.lineNo.visibility = View.GONE
                        holder.body.text = ""
                    }
                }
            }
        }

        private fun getBlock(position: Int): ContentBlock? {
            val windowIdx = position.toLong() / WINDOW_SIZE
            val window = cache.get(windowIdx)
            if (window != null) {
                val offset = (position.toLong() - windowIdx * WINDOW_SIZE).toInt()
                return window.blocks.getOrNull(offset)
            }
            requestWindow(windowIdx)
            return null
        }

        private fun prefetchWindow(currentWindow: Long) {
            if (currentWindow > 0 && cache.get(currentWindow - 1) == null) {
                requestWindow(currentWindow - 1)
            }
            val nextStart = (currentWindow + 1) * WINDOW_SIZE
            if (nextStart < totalItems && cache.get(currentWindow + 1) == null) {
                requestWindow(currentWindow + 1)
            }
        }

        private fun requestWindow(windowIdx: Long) {
            val docSession = activeSession ?: return
            synchronized(inFlight) {
                if (!inFlight.add(windowIdx)) return
            }
            val start = windowIdx * WINDOW_SIZE
            ioExecutor.execute {
                val loaded = try {
                    docSession.readWindow(start.toULong(), WINDOW_SIZE.toUInt())
                } catch (_: Throwable) {
                    null
                }
                runOnUiThread {
                    synchronized(inFlight) { inFlight.remove(windowIdx) }
                    if (isDestroyed || isFinishing || activeSession !== docSession) return@runOnUiThread
                    if (loaded != null) {
                        cache.put(windowIdx, loaded)
                        val itemStart = start.toInt()
                        val itemCount = loaded.blocks.size.coerceAtMost((totalItems - start).toInt())
                        if (itemCount > 0) {
                            notifyItemRangeChanged(itemStart, itemCount)
                        }
                    }
                }
            }
        }
    }

    private class TextHolder(
        val row: LinearLayout,
        val lineNo: TextView,
        val body: TextView,
    ) : RecyclerView.ViewHolder(row)

    private class RuleHolder(view: View) : RecyclerView.ViewHolder(view)
    private class TableHolder(val container: LinearLayout) : RecyclerView.ViewHolder(container)

    companion object {
        private const val WINDOW_SIZE = 128L
        private const val MAX_CACHED_WINDOWS = 16
        private const val VIEW_TEXT = 0
        private const val VIEW_RULE = 1
        private const val VIEW_TABLE = 2
    }
}
