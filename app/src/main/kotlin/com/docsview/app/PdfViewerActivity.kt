package com.docsview.app

import android.app.Activity
import android.app.AlertDialog
import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.ColorMatrixColorFilter
import android.graphics.pdf.PdfRenderer
import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.text.InputType
import android.util.LruCache
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.ProgressBar
import android.widget.TextView
import androidx.recyclerview.widget.LinearLayoutManager
import androidx.recyclerview.widget.RecyclerView
import com.docsview.core.validatePdfHeader
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Native Android PdfRenderer viewer with Rust header validation, lazy page rendering,
 * memory-bounded LRU bitmap caching, pinch/double-tap zoom, and night invert toggle.
 */
class PdfViewerActivity : Activity() {
    private val renderExecutor = Executors.newSingleThreadExecutor()
    private val rendererLock = Any()
    private val closing = AtomicBoolean(false)

    private var pdfDescriptor: ParcelFileDescriptor? = null
    private var pdfRenderer: PdfRenderer? = null
    private var tempSpoolFile: File? = null
    private var pageCount = 0
    private var defaultAspect = 1.414f
    private var invertColors = false
    private var renderScale = 1f
    private var fileUriString: String? = null
    private var displayTitle = "Document.pdf"
    private var initialSavedPage = 0

    private lateinit var bitmapCache: LruCache<Int, Bitmap>
    private lateinit var titleView: TextView
    private lateinit var subtitleView: TextView
    private lateinit var loadingView: ProgressBar
    private lateinit var errorView: TextView
    private lateinit var pagePill: TextView
    private lateinit var recyclerView: RecyclerView
    private lateinit var zoomContainer: ZoomFrameLayout
    private lateinit var adapter: PdfPageAdapter

    private val invertFilter = ColorMatrixColorFilter(
        floatArrayOf(
            -0.92f, 0f, 0f, 0f, 238f,
            0f, -0.92f, 0f, 0f, 236f,
            0f, 0f, -0.92f, 0f, 230f,
            0f, 0f, 0f, 1f, 0f,
        ),
    )

    override fun onCreate(savedInstanceState: Bundle?) {
        RecentFilesStore.applyLegacyThemeIfNeeded(this)
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_pdf_viewer)

        fileUriString = intent.data?.toString()
        initialSavedPage = fileUriString?.let {
            RecentFilesStore.getLastPosition(this, it).coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
        } ?: 0

        val maxCacheKb = ((Runtime.getRuntime().maxMemory() / 1024L) / 6L)
            .coerceIn(16_384L, 98_304L)
            .toInt()
        bitmapCache = object : LruCache<Int, Bitmap>(maxCacheKb) {
            override fun sizeOf(key: Int, value: Bitmap): Int = (value.allocationByteCount / 1024).coerceAtLeast(1)
        }

        titleView = findViewById(R.id.pdfTitle)
        subtitleView = findViewById(R.id.pdfSubtitle)
        loadingView = findViewById(R.id.pdfLoading)
        errorView = findViewById(R.id.pdfError)
        pagePill = findViewById(R.id.pagePill)
        recyclerView = findViewById(R.id.pdfPages)
        zoomContainer = findViewById(R.id.zoomContainer)
        FileRouter.applySystemBarInsets(
            root = findViewById(R.id.pdfViewerRoot),
            topBar = findViewById(R.id.topBar),
            bottomPadded = recyclerView,
            bottomMarginView = pagePill,
        )

        val name = intent.getStringExtra(FileRouter.EXTRA_FILE_NAME) ?: "Document.pdf"
        displayTitle = name
        titleView.text = name

        findViewById<ImageButton>(R.id.backButton).setOnClickListener { finish() }
        findViewById<ImageButton>(R.id.invertButton).setOnClickListener {
            invertColors = !invertColors
            adapter.notifyDataSetChanged()
        }
        pagePill.setOnClickListener { showJumpDialog() }

        zoomContainer.onScaleSettled = { scale ->
            val target = scale.coerceIn(1f, 2.5f)
            if (kotlin.math.abs(target - renderScale) >= 0.35f) {
                renderScale = target
                bitmapCache.evictAll()
                adapter.notifyDataSetChanged()
            }
        }

        val lm = LinearLayoutManager(this)
        recyclerView.layoutManager = lm
        adapter = PdfPageAdapter()
        recyclerView.adapter = adapter
        recyclerView.addOnScrollListener(object : RecyclerView.OnScrollListener() {
            override fun onScrolled(rv: RecyclerView, dx: Int, dy: Int) {
                updatePageLabel(lm)
            }
        })

        openPdf()
    }

    private fun openPdf() {
        val uri = intent.data
        if (uri == null) {
            showError(getString(R.string.error_no_uri))
            return
        }
        val sizeBytes = intent.getLongExtra(FileRouter.EXTRA_SIZE_BYTES, -1L)

        renderExecutor.execute {
            try {
                // Validate signature using Rust PDF module first for clearer damaged-file errors.
                val header = FileRouter.readHeaderBytes(applicationContext, uri, maxBytes = 1024)
                validatePdfHeader(header, sizeBytes)

                val opened = try {
                    val pfd = contentResolver.openFileDescriptor(uri, "r")
                        ?: throw IOException("Provider returned no file descriptor.")
                    Pair(pfd, PdfRenderer(pfd))
                } catch (io: IOException) {
                    // Fallback: spool non-seekable streams into cacheDir so PdfRenderer can seek.
                    val tmp = File.createTempFile("docsview_pdf_", ".pdf", cacheDir)
                    tempSpoolFile = tmp
                    contentResolver.openInputStream(uri)?.use { input ->
                        FileOutputStream(tmp).use { out -> input.copyTo(out) }
                    } ?: throw io
                    val pfd = ParcelFileDescriptor.open(tmp, ParcelFileDescriptor.MODE_READ_ONLY)
                    Pair(pfd, PdfRenderer(pfd))
                }

                val pfd = opened.first
                val renderer = opened.second
                val count = renderer.pageCount
                if (count <= 0) {
                    renderer.close()
                    pfd.close()
                    runOnUiThread { showError("This PDF contains no pages.") }
                    return@execute
                }

                var aspect = 1.414f
                renderer.openPage(0).use { firstPage ->
                    if (firstPage.width > 0) {
                        aspect = (firstPage.height.toFloat() / firstPage.width.toFloat()).coerceIn(0.4f, 3.0f)
                    }
                }

                synchronized(rendererLock) {
                    if (closing.get()) {
                        renderer.close()
                        pfd.close()
                        return@execute
                    }
                    pdfDescriptor = pfd
                    pdfRenderer = renderer
                }

                runOnUiThread {
                    if (isDestroyed || isFinishing) return@runOnUiThread
                    pageCount = count
                    defaultAspect = aspect
                    val sizeLabel = FileRouter.formatBytes(sizeBytes)
                    subtitleView.text = "$count ${if (count == 1) "page" else "pages"} · $sizeLabel"
                    loadingView.visibility = View.GONE
                    pagePill.visibility = View.VISIBLE
                    adapter.notifyDataSetChanged()
                    val lm = recyclerView.layoutManager as LinearLayoutManager
                    val uriKey = fileUriString
                    if (uriKey != null) {
                        RecentFilesStore.recordOpen(this, uriKey, displayTitle, "PDF")
                        val saved = initialSavedPage.coerceIn(0, (count - 1).coerceAtLeast(0))
                        if (saved > 0) {
                            lm.scrollToPositionWithOffset(saved, 0)
                        }
                    }
                    updatePageLabel(lm)
                }
            } catch (_: SecurityException) {
                runOnUiThread { showError("This PDF is password-protected or cannot be accessed.") }
            } catch (t: Throwable) {
                runOnUiThread {
                    showError(FileRouter.formatError(t, "This PDF appears damaged or could not be opened."))
                }
            }
        }
    }

    private fun updatePageLabel(lm: LinearLayoutManager) {
        if (pageCount <= 0) return
        val current = lm.findFirstVisibleItemPosition().coerceAtLeast(0) + 1
        pagePill.text = "Page $current / $pageCount"
    }

    private fun showJumpDialog() {
        if (pageCount <= 1) return
        val input = EditText(this).apply {
            inputType = InputType.TYPE_CLASS_NUMBER
            hint = "1 – $pageCount"
        }
        AlertDialog.Builder(this)
            .setTitle("Jump to page")
            .setView(input)
            .setPositiveButton("Go") { _, _ ->
                val target = input.text.toString().toIntOrNull() ?: return@setPositiveButton
                val idx = (target - 1).coerceIn(0, pageCount - 1)
                (recyclerView.layoutManager as LinearLayoutManager).scrollToPositionWithOffset(idx, 0)
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun showError(msg: String) {
        loadingView.visibility = View.GONE
        findViewById<View>(R.id.invertButton)?.visibility = View.GONE
        pagePill.visibility = View.GONE
        errorView.text = msg
        errorView.visibility = View.VISIBLE
    }

    override fun onPause() {
        val uriKey = fileUriString
        if (uriKey != null && pageCount > 0) {
            val pos = (recyclerView.layoutManager as? LinearLayoutManager)
                ?.findFirstVisibleItemPosition()
                ?.coerceAtLeast(0)
                ?.toLong() ?: 0L
            RecentFilesStore.updatePosition(
                context = this,
                uri = uriKey,
                position = pos,
                displayName = displayTitle,
                formatLabel = "PDF",
            )
        }
        super.onPause()
    }

    override fun onDestroy() {
        closing.set(true)
        renderExecutor.shutdown()
        try {
            renderExecutor.awaitTermination(500, TimeUnit.MILLISECONDS)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
        synchronized(rendererLock) {
            try {
                pdfRenderer?.close()
            } catch (_: Throwable) {
            }
            pdfRenderer = null
            try {
                pdfDescriptor?.close()
            } catch (_: Throwable) {
            }
            pdfDescriptor = null
        }
        tempSpoolFile?.delete()
        tempSpoolFile = null
        bitmapCache.evictAll()
        super.onDestroy()
    }

    private inner class PdfPageAdapter : RecyclerView.Adapter<PageHolder>() {
        private val inFlight = mutableSetOf<Int>()
        private val aspectByPage = mutableMapOf<Int, Float>()

        override fun getItemCount(): Int = pageCount

        override fun onCreateViewHolder(parent: ViewGroup, viewType: Int): PageHolder {
            val dp = resources.displayMetrics.density
            val frame = FrameLayout(this@PdfViewerActivity).apply {
                layoutParams = RecyclerView.LayoutParams(
                    RecyclerView.LayoutParams.MATCH_PARENT,
                    RecyclerView.LayoutParams.WRAP_CONTENT,
                ).apply {
                    setMargins((8 * dp).toInt(), (4 * dp).toInt(), (8 * dp).toInt(), (8 * dp).toInt())
                }
                setBackgroundColor(Color.WHITE)
                elevation = 2 * dp
            }
            val img = ImageView(this@PdfViewerActivity).apply {
                scaleType = ImageView.ScaleType.FIT_CENTER
                adjustViewBounds = true
                layoutParams = FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT,
                )
            }
            frame.addView(img)
            return PageHolder(frame, img)
        }

        override fun onBindViewHolder(holder: PageHolder, position: Int) {
            val dp = resources.displayMetrics.density
            val targetWidth = (resources.displayMetrics.widthPixels - (16 * dp).toInt()).coerceAtLeast(320)
            val aspect = aspectByPage[position] ?: defaultAspect
            holder.image.layoutParams.height = (targetWidth * aspect).toInt()
            holder.image.colorFilter = if (invertColors) invertFilter else null

            val cached = bitmapCache.get(position)
            if (cached != null && !cached.isRecycled) {
                holder.image.setImageBitmap(cached)
                return
            }

            holder.image.setImageDrawable(null)
            holder.image.tag = position
            requestRender(position, targetWidth, holder)
        }

        private fun requestRender(pageIdx: Int, viewWidthPx: Int, holder: PageHolder) {
            synchronized(inFlight) {
                if (!inFlight.add(pageIdx)) return
            }
            val renderWidth = (viewWidthPx * renderScale).toInt().coerceIn(320, 2048)

            renderExecutor.execute {
                var rendered: Bitmap? = null
                var computedAspect: Float? = null
                synchronized(rendererLock) {
                    if (closing.get()) return@execute
                    val renderer = pdfRenderer ?: return@execute
                    try {
                        renderer.openPage(pageIdx).use { page ->
                            val aspect = if (page.width > 0) {
                                (page.height.toFloat() / page.width.toFloat()).coerceIn(0.4f, 3.0f)
                            } else {
                                defaultAspect
                            }
                            computedAspect = aspect
                            val renderHeight = (renderWidth * aspect).toInt().coerceIn(200, 3200)
                            val bmp = Bitmap.createBitmap(renderWidth, renderHeight, Bitmap.Config.ARGB_8888)
                            bmp.eraseColor(Color.WHITE)
                            page.render(bmp, null, null, PdfRenderer.Page.RENDER_MODE_FOR_DISPLAY)
                            rendered = bmp
                        }
                    } catch (_: Throwable) {
                        rendered = null
                    }
                }

                runOnUiThread {
                    synchronized(inFlight) { inFlight.remove(pageIdx) }
                    if (closing.get() || isDestroyed || isFinishing) {
                        rendered?.recycle()
                        return@runOnUiThread
                    }
                    val bmp = rendered ?: return@runOnUiThread
                    computedAspect?.let { aspectByPage[pageIdx] = it }
                    bitmapCache.put(pageIdx, bmp)
                    if (holder.image.tag == pageIdx) {
                        holder.image.layoutParams.height =
                            (viewWidthPx * (computedAspect ?: defaultAspect)).toInt()
                        holder.image.setImageBitmap(bmp)
                    } else {
                        notifyItemChanged(pageIdx)
                    }
                }
            }
        }
    }

    private class PageHolder(
        val frame: FrameLayout,
        val image: ImageView,
    ) : RecyclerView.ViewHolder(frame)
}
