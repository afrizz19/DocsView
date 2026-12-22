package com.docsview.app

import android.app.Activity
import android.app.AlertDialog
import android.graphics.Typeface
import android.os.Bundle
import android.text.InputType
import android.text.TextUtils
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
import com.docsview.core.DocMetadata
import com.docsview.core.DocSession
import com.docsview.core.SheetInfo
import com.docsview.core.SheetWindow
import java.util.concurrent.Executors

/**
 * View-only spreadsheet viewer for XLSX, XLS, ODS, and CSV.
 * Uses a single HorizontalScrollView wrapping pinned column headers and a virtualized
 * vertical RecyclerView backed by lazy Rust windows.
 */
class SpreadsheetViewerActivity : Activity() {
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var session: DocSession? = null
    private var metadata: DocMetadata? = null
    private var sheetList: List<SheetInfo> = emptyList()
    private var activeSheetIndex = 0
    private var activeColCount = 0
    private var activeTotalRows = 0L
    private var colWidthsPx = IntArray(0)
    private var rowGutterPx = 0
    private var fileUriString: String? = null
    private var initialSavedPos = 0L
    private var workbookReady = false

    private lateinit var titleView: TextView
    private lateinit var subtitleView: TextView
    private lateinit var tabsScroll: View
    private lateinit var tabsRow: LinearLayout
    private lateinit var tabsDivider: View
    private lateinit var warningView: TextView
    private lateinit var colHeaderRow: LinearLayout
    private lateinit var recyclerView: RecyclerView
    private lateinit var loadingView: ProgressBar
    private lateinit var errorView: TextView
    private lateinit var rowPill: TextView
    private lateinit var adapter: GridAdapter

    override fun onCreate(savedInstanceState: Bundle?) {
        RecentFilesStore.applyLegacyThemeIfNeeded(this)
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_spreadsheet_viewer)
        fileUriString = intent.data?.toString()
        initialSavedPos = fileUriString?.let { RecentFilesStore.getLastPosition(this, it) } ?: 0L

        titleView = findViewById(R.id.sheetTitle)
        subtitleView = findViewById(R.id.sheetSubtitle)
        tabsScroll = findViewById(R.id.sheetTabsScroll)
        tabsRow = findViewById(R.id.sheetTabsRow)
        tabsDivider = findViewById(R.id.sheetTabsDivider)
        warningView = findViewById(R.id.sheetWarning)
        colHeaderRow = findViewById(R.id.colHeaderRow)
        recyclerView = findViewById(R.id.sheetGrid)
        loadingView = findViewById(R.id.sheetLoading)
        errorView = findViewById(R.id.sheetError)
        rowPill = findViewById(R.id.rowPill)

        FileRouter.applySystemBarInsets(
            root = findViewById(R.id.sheetViewerRoot),
            topBar = findViewById(R.id.topBar),
            bottomPadded = recyclerView,
            bottomMarginView = rowPill,
        )

        titleView.text = intent.getStringExtra(FileRouter.EXTRA_FILE_NAME) ?: "Spreadsheet"
        findViewById<ImageButton>(R.id.backButton).setOnClickListener { finish() }
        rowPill.setOnClickListener { showJumpDialog() }

        val lm = LinearLayoutManager(this)
        recyclerView.layoutManager = lm
        adapter = GridAdapter()
        recyclerView.adapter = adapter
        recyclerView.addOnScrollListener(object : RecyclerView.OnScrollListener() {
            override fun onScrolled(rv: RecyclerView, dx: Int, dy: Int) {
                updateRowPill(lm)
            }
        })

        openWorkbook()
    }

    private fun openWorkbook() {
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
                val sheets = opened.sheets()
                if (sheets.isEmpty()) {
                    opened.close()
                    runOnUiThread { showError("This spreadsheet contains no readable sheets.") }
                    return@execute
                }
                val savedSheet = RecentFilesStore.decodeSheetIndex(initialSavedPos)
                    .coerceIn(0, sheets.lastIndex)
                val savedRow = RecentFilesStore.decodeSheetRow(initialSavedPos)
                val firstWin = opened.readSheetWindow(savedSheet.toUInt(), 0uL, WINDOW_SIZE.toUInt())

                runOnUiThread {
                    if (isDestroyed || isFinishing) {
                        opened.close()
                        return@runOnUiThread
                    }
                    session = opened
                    metadata = meta
                    sheetList = sheets
                    workbookReady = true
                    fileUriString?.let { uriStr ->
                        RecentFilesStore.recordOpen(applicationContext, uriStr, meta.title, meta.displayLabel)
                    }
                    titleView.text = meta.title
                    activeSheetIndex = savedSheet
                    renderSheetTabs()
                    applySheetWindow(savedSheet, firstWin, initialRow = savedRow)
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

    private fun switchSheet(index: Int) {
        val doc = session ?: return
        if (index == activeSheetIndex && errorView.visibility != View.VISIBLE) return
        activeSheetIndex = index
        renderSheetTabs()
        loadingView.visibility = View.VISIBLE
        errorView.visibility = View.GONE
        adapter.clear()

        ioExecutor.execute {
            try {
                val win = doc.readSheetWindow(index.toUInt(), 0uL, WINDOW_SIZE.toUInt())
                runOnUiThread {
                    if (isDestroyed || isFinishing || session !== doc || activeSheetIndex != index) {
                        return@runOnUiThread
                    }
                    applySheetWindow(index, win, initialRow = 0)
                    saveCurrentPosition()
                }
            } catch (t: Throwable) {
                runOnUiThread {
                    if (!isDestroyed && !isFinishing && activeSheetIndex == index) {
                        showError(FileRouter.formatError(t, "Could not read this sheet."))
                    }
                }
            }
        }
    }

    private fun applySheetWindow(sheetIdx: Int, firstWindow: SheetWindow, initialRow: Int = 0) {
        loadingView.visibility = View.GONE
        activeSheetIndex = sheetIdx
        activeTotalRows = firstWindow.totalRows.toLong().coerceAtMost(Int.MAX_VALUE.toLong())

        val rawCols = firstWindow.colCount.toInt().coerceAtLeast(1)
        activeColCount = rawCols.coerceAtMost(MAX_DISPLAY_COLS)
        colWidthsPx = computeColWidths(firstWindow, activeColCount)
        rowGutterPx = computeRowGutterWidth(activeTotalRows)

        val meta = metadata
        val sizeStr = if (meta != null) FileRouter.formatBytes(meta.fileSize.toLong()) else ""
        val sheetLabel = if (sheetList.size > 1) "${sheetList.size} sheets" else sheetList.getOrNull(0)?.name.orEmpty()
        subtitleView.text = listOf(
            meta?.displayLabel.orEmpty(),
            sheetLabel,
            "%,d × %d".format(activeTotalRows, rawCols),
            sizeStr,
        ).filter { it.isNotBlank() }.joinToString(" · ")

        val warnParts = mutableListOf<String>()
        meta?.warning?.let { warnParts.add(it) }
        if (rawCols > MAX_DISPLAY_COLS) {
            warnParts.add("Showing first $MAX_DISPLAY_COLS of $rawCols columns.")
        }
        if (warnParts.isNotEmpty()) {
            warningView.text = warnParts.joinToString(" ")
            warningView.visibility = View.VISIBLE
        } else {
            warningView.visibility = View.GONE
        }

        renderColumnHeaders()
        if (activeTotalRows == 0L) {
            rowPill.visibility = View.GONE
            errorView.text = "This sheet is empty."
            errorView.visibility = View.VISIBLE
            adapter.clear()
            return
        }

        errorView.visibility = View.GONE
        adapter.attach(session!!, sheetIdx, activeTotalRows, activeColCount, firstWindow)
        val lm = recyclerView.layoutManager as LinearLayoutManager
        val clampedRow = initialRow.coerceIn(0, (activeTotalRows - 1L).coerceAtLeast(0L).toInt())
        lm.scrollToPositionWithOffset(clampedRow, 0)
        rowPill.visibility = View.VISIBLE
        updateRowPill(lm)
    }

    private fun saveCurrentPosition() {
        if (!workbookReady) return
        val uriStr = fileUriString ?: return
        val lm = recyclerView.layoutManager as? LinearLayoutManager ?: return
        val firstRow = lm.findFirstVisibleItemPosition().coerceAtLeast(0)
        val encoded = RecentFilesStore.encodeSheetPosition(activeSheetIndex, firstRow)
        RecentFilesStore.updatePosition(
            context = applicationContext,
            uri = uriStr,
            position = encoded,
            displayName = metadata?.title,
            formatLabel = metadata?.displayLabel,
        )
    }

    override fun onPause() {
        saveCurrentPosition()
        super.onPause()
    }

    private fun renderSheetTabs() {
        tabsRow.removeAllViews()
        if (sheetList.size <= 1) {
            tabsScroll.visibility = View.GONE
            tabsDivider.visibility = View.GONE
            return
        }
        tabsScroll.visibility = View.VISIBLE
        tabsDivider.visibility = View.VISIBLE
        val dp = resources.displayMetrics.density

        sheetList.forEachIndexed { idx, info ->
            val selected = idx == activeSheetIndex
            val tab = TextView(this).apply {
                text = info.name
                textSize = 12f
                setTypeface(null, if (selected) Typeface.BOLD else Typeface.NORMAL)
                setTextColor(getColor(if (selected) R.color.accent else R.color.text_secondary))
                setBackgroundResource(if (selected) R.drawable.bg_pill_ready else R.drawable.bg_pill)
                setPadding((14 * dp).toInt(), (7 * dp).toInt(), (14 * dp).toInt(), (7 * dp).toInt())
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                ).apply {
                    marginEnd = (8 * dp).toInt()
                }
                setOnClickListener { switchSheet(idx) }
            }
            tabsRow.addView(tab)
        }
    }

    private fun renderColumnHeaders() {
        colHeaderRow.removeAllViews()
        val dp = resources.displayMetrics.density
        val padH = (8 * dp).toInt()
        val padV = (7 * dp).toInt()

        val corner = TextView(this).apply {
            text = "#"
            textSize = 11f
            gravity = Gravity.CENTER
            setTypeface(null, Typeface.BOLD)
            setTextColor(getColor(R.color.text_secondary))
            setPadding((4 * dp).toInt(), padV, (4 * dp).toInt(), padV)
            layoutParams = LinearLayout.LayoutParams(rowGutterPx, LinearLayout.LayoutParams.WRAP_CONTENT)
        }
        colHeaderRow.addView(corner)

        for (c in 0 until activeColCount) {
            val tv = TextView(this).apply {
                text = colName(c)
                textSize = 11f
                gravity = Gravity.CENTER
                setTypeface(null, Typeface.BOLD)
                setTextColor(getColor(R.color.text_primary))
                setPadding(padH, padV, padH, padV)
                layoutParams = LinearLayout.LayoutParams(colWidthsPx[c], LinearLayout.LayoutParams.WRAP_CONTENT)
            }
            colHeaderRow.addView(tv)
        }
    }

    private fun computeColWidths(sample: SheetWindow, colCount: Int): IntArray {
        val dp = resources.displayMetrics.density
        val minPx = (72 * dp).toInt()
        val maxPx = (220 * dp).toInt()
        val widths = IntArray(colCount) { minPx }
        val maxChars = IntArray(colCount) { colName(it).length.coerceAtLeast(4) }

        for (row in sample.rows) {
            val limit = row.size.coerceAtMost(colCount)
            for (c in 0 until limit) {
                val len = row[c].length.coerceAtMost(32)
                if (len > maxChars[c]) maxChars[c] = len
            }
        }
        for (c in 0 until colCount) {
            val est = ((maxChars[c] * 7.6f + 22f) * dp).toInt()
            widths[c] = est.coerceIn(minPx, maxPx)
        }
        return widths
    }

    private fun computeRowGutterWidth(totalRows: Long): Int {
        val dp = resources.displayMetrics.density
        val digits = totalRows.toString().length.coerceAtLeast(3)
        return ((digits * 8f + 16f) * dp).toInt().coerceAtLeast((44 * dp).toInt())
    }

    private fun updateRowPill(lm: LinearLayoutManager) {
        if (activeTotalRows <= 0L) return
        val first = lm.findFirstVisibleItemPosition().coerceAtLeast(0) + 1
        rowPill.text = "Row %,d / %,d".format(first.coerceAtMost(activeTotalRows.toInt()), activeTotalRows)
    }

    private fun showJumpDialog() {
        if (activeTotalRows <= 1L) return
        val input = EditText(this).apply {
            inputType = InputType.TYPE_CLASS_NUMBER
            hint = "1 – $activeTotalRows"
        }
        AlertDialog.Builder(this)
            .setTitle("Jump to row")
            .setView(input)
            .setPositiveButton("Go") { _, _ ->
                val target = input.text.toString().toLongOrNull() ?: return@setPositiveButton
                val idx = (target - 1L).coerceIn(0L, activeTotalRows - 1L).toInt()
                (recyclerView.layoutManager as LinearLayoutManager).scrollToPositionWithOffset(idx, 0)
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun showCellDialog(rowIdx: Int, colIdx: Int, value: String) {
        if (value.isEmpty()) return
        AlertDialog.Builder(this)
            .setTitle("${colName(colIdx)}${rowIdx + 1}")
            .setMessage(value)
            .setPositiveButton("Close", null)
            .show()
    }

    private fun showError(msg: String) {
        loadingView.visibility = View.GONE
        warningView.visibility = View.GONE
        rowPill.visibility = View.GONE
        if (!workbookReady) {
            tabsScroll.visibility = View.GONE
            tabsDivider.visibility = View.GONE
            colHeaderRow.visibility = View.GONE
        }
        errorView.text = msg
        errorView.visibility = View.VISIBLE
    }

    override fun onDestroy() {
        adapter.clear()
        ioExecutor.shutdown()
        session?.close()
        session = null
        super.onDestroy()
    }

    private inner class GridAdapter : RecyclerView.Adapter<RowHolder>() {
        private var activeSession: DocSession? = null
        private var sheetIdx = 0
        private var totalRows = 0L
        private var colCount = 0
        private val cache = LruCache<Long, SheetWindow>(MAX_CACHED_WINDOWS)
        private val inFlight = mutableSetOf<Long>()

        fun attach(
            docSession: DocSession,
            sheetIndex: Int,
            rows: Long,
            cols: Int,
            firstWindow: SheetWindow,
        ) {
            activeSession = docSession
            sheetIdx = sheetIndex
            totalRows = rows
            colCount = cols
            cache.evictAll()
            inFlight.clear()
            cache.put(0L, firstWindow)
            notifyDataSetChanged()
        }

        fun clear() {
            activeSession = null
            totalRows = 0L
            colCount = 0
            cache.evictAll()
            inFlight.clear()
            notifyDataSetChanged()
        }

        override fun getItemCount(): Int = totalRows.toInt()

        override fun getItemViewType(position: Int): Int = colCount

        override fun onCreateViewHolder(parent: ViewGroup, viewType: Int): RowHolder {
            val dp = resources.displayMetrics.density
            val dividerPx = (1 * dp).toInt().coerceAtLeast(1)
            val padH = (8 * dp).toInt()
            val padV = (7 * dp).toInt()
            val cols = viewType.coerceAtLeast(1)

            val rowLayout = LinearLayout(this@SpreadsheetViewerActivity).apply {
                orientation = LinearLayout.HORIZONTAL
                layoutParams = RecyclerView.LayoutParams(
                    RecyclerView.LayoutParams.WRAP_CONTENT,
                    RecyclerView.LayoutParams.WRAP_CONTENT,
                )
                setPadding(0, 0, 0, dividerPx)
                setBackgroundColor(getColor(R.color.divider))
            }

            val rowNo = TextView(this@SpreadsheetViewerActivity).apply {
                textSize = 11f
                typeface = Typeface.MONOSPACE
                gravity = Gravity.END or Gravity.CENTER_VERTICAL
                setTextColor(getColor(R.color.text_line_no))
                setBackgroundColor(getColor(R.color.bg_chip))
                setPadding((4 * dp).toInt(), padV, (6 * dp).toInt(), padV)
                layoutParams = LinearLayout.LayoutParams(
                    rowGutterPx,
                    LinearLayout.LayoutParams.MATCH_PARENT,
                ).apply {
                    marginEnd = dividerPx
                }
            }
            rowLayout.addView(rowNo)

            val cells = ArrayList<TextView>(cols)
            for (c in 0 until cols) {
                val widthPx = colWidthsPx.getOrElse(c) { (80 * dp).toInt() }
                val cell = TextView(this@SpreadsheetViewerActivity).apply {
                    textSize = 12.5f
                    maxLines = 1
                    ellipsize = TextUtils.TruncateAt.END
                    setTextColor(getColor(R.color.text_primary))
                    setPadding(padH, padV, padH, padV)
                    layoutParams = LinearLayout.LayoutParams(
                        widthPx,
                        LinearLayout.LayoutParams.WRAP_CONTENT,
                    ).apply {
                        marginEnd = dividerPx
                    }
                }
                rowLayout.addView(cell)
                cells.add(cell)
            }
            return RowHolder(rowLayout, rowNo, cells)
        }

        override fun onBindViewHolder(holder: RowHolder, position: Int) {
            holder.rowNo.text = (position + 1).toString()
            val rowBg = getColor(if (position % 2 == 0) R.color.bg_surface else R.color.bg_canvas)
            val rowData = getRow(position)
            prefetch(position.toLong() / WINDOW_SIZE)

            for (c in holder.cells.indices) {
                val tv = holder.cells[c]
                val value = rowData?.getOrNull(c).orEmpty()
                tv.setBackgroundColor(rowBg)
                tv.text = value
                tv.gravity = if (looksNumeric(value)) Gravity.END or Gravity.CENTER_VERTICAL else Gravity.START or Gravity.CENTER_VERTICAL
                tv.setOnClickListener {
                    if (value.isNotEmpty()) showCellDialog(position, c, value)
                }
            }
        }

        private fun getRow(position: Int): List<String>? {
            val winIdx = position.toLong() / WINDOW_SIZE
            val win = cache.get(winIdx)
            if (win != null) {
                val offset = (position.toLong() - winIdx * WINDOW_SIZE).toInt()
                return win.rows.getOrNull(offset)
            }
            requestWindow(winIdx)
            return null
        }

        private fun prefetch(winIdx: Long) {
            if (winIdx > 0 && cache.get(winIdx - 1) == null) {
                requestWindow(winIdx - 1)
            }
            val nextStart = (winIdx + 1) * WINDOW_SIZE
            if (nextStart < totalRows && cache.get(winIdx + 1) == null) {
                requestWindow(winIdx + 1)
            }
        }

        private fun requestWindow(winIdx: Long) {
            val doc = activeSession ?: return
            val targetSheet = sheetIdx
            synchronized(inFlight) {
                if (!inFlight.add(winIdx)) return
            }
            val start = winIdx * WINDOW_SIZE
            ioExecutor.execute {
                val loaded = try {
                    doc.readSheetWindow(targetSheet.toUInt(), start.toULong(), WINDOW_SIZE.toUInt())
                } catch (_: Throwable) {
                    null
                }
                runOnUiThread {
                    synchronized(inFlight) { inFlight.remove(winIdx) }
                    if (isDestroyed || isFinishing || activeSession !== doc || sheetIdx != targetSheet) {
                        return@runOnUiThread
                    }
                    if (loaded != null) {
                        cache.put(winIdx, loaded)
                        val count = loaded.rows.size.coerceAtMost((totalRows - start).toInt())
                        if (count > 0) notifyItemRangeChanged(start.toInt(), count)
                    }
                }
            }
        }
    }

    private class RowHolder(
        val root: LinearLayout,
        val rowNo: TextView,
        val cells: List<TextView>,
    ) : RecyclerView.ViewHolder(root)

    companion object {
        private const val WINDOW_SIZE = 64L
        private const val MAX_CACHED_WINDOWS = 16
        private const val MAX_DISPLAY_COLS = 64

        private fun colName(index: Int): String {
            var n = index
            val sb = StringBuilder()
            do {
                sb.append(('A' + (n % 26)))
                n = (n / 26) - 1
            } while (n >= 0)
            return sb.reverse().toString()
        }

        private fun looksNumeric(s: String): Boolean {
            if (s.isEmpty() || s.length > 24) return false
            var seenDigit = false
            var i = if (s[0] == '-' || s[0] == '+' || s[0] == '$') 1 else 0
            if (i >= s.length) return false
            while (i < s.length) {
                val ch = s[i]
                if (ch in '0'..'9') {
                    seenDigit = true
                } else if (ch != '.' && ch != ',' && ch != '%') {
                    return false
                }
                i++
            }
            return seenDigit
        }
    }
}
