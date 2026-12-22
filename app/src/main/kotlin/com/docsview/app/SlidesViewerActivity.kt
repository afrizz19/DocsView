package com.docsview.app

import android.app.Activity
import android.app.AlertDialog
import android.graphics.Bitmap
import android.graphics.Typeface
import android.os.Bundle
import android.text.InputType
import android.view.GestureDetector
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.HorizontalScrollView
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.ScrollView
import android.widget.TextView
import com.docsview.core.ContentBlock
import com.docsview.core.DocMetadata
import com.docsview.core.DocSession
import com.docsview.core.TextStyle
import java.util.concurrent.Executors
import kotlin.math.abs

/**
 * Slide-by-slide viewer for PPTX, ODP, and legacy PPT presentations.
 * Lightweight touch swipe + Prev/Next + slide jump dialog with zero ViewPager2 dependency.
 */
class SlidesViewerActivity : Activity() {
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var session: DocSession? = null
    private var metadata: DocMetadata? = null
    private var slideCount = 0
    private var currentSlide = 0
    private var usingWindowFallback = false
    private val fallbackBlocks = mutableListOf<ContentBlock>()
    private val knownSlideTitles = mutableMapOf<Int, String>()
    private var fileUriString: String? = null
    private var initialSavedSlide = 0
    private var ready = false

    private lateinit var titleView: TextView
    private lateinit var subtitleView: TextView
    private lateinit var warningBanner: TextView
    private lateinit var slideScroll: ScrollView
    private lateinit var slideCard: LinearLayout
    private lateinit var loadingView: ProgressBar
    private lateinit var errorView: TextView
    private lateinit var slideListButton: ImageButton
    private lateinit var bottomNavDivider: View
    private lateinit var bottomNav: View
    private lateinit var prevButton: ImageButton
    private lateinit var nextButton: ImageButton
    private lateinit var counterPill: TextView
    private lateinit var gestureDetector: GestureDetector

    private var touchStartedInHScroll = false

    override fun onCreate(savedInstanceState: Bundle?) {
        RecentFilesStore.applyLegacyThemeIfNeeded(this)
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_slides)

        fileUriString = intent.data?.toString()
        initialSavedSlide = fileUriString?.let {
            RecentFilesStore.getLastPosition(this, it).coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
        } ?: 0

        titleView = findViewById(R.id.slidesTitle)
        subtitleView = findViewById(R.id.slidesSubtitle)
        warningBanner = findViewById(R.id.warningBanner)
        slideScroll = findViewById(R.id.slideScroll)
        slideCard = findViewById(R.id.slideCard)
        loadingView = findViewById(R.id.slidesLoading)
        errorView = findViewById(R.id.slidesError)
        slideListButton = findViewById(R.id.slideListButton)
        bottomNavDivider = findViewById(R.id.bottomNavDivider)
        bottomNav = findViewById(R.id.bottomNav)
        prevButton = findViewById(R.id.prevSlideButton)
        nextButton = findViewById(R.id.nextSlideButton)
        counterPill = findViewById(R.id.slideCounterPill)

        FileRouter.applySystemBarInsets(
            root = findViewById(R.id.slidesRoot),
            topBar = findViewById(R.id.topBar),
            bottomPadded = bottomNav,
        )

        titleView.text = intent.getStringExtra(FileRouter.EXTRA_FILE_NAME) ?: "Presentation"
        findViewById<ImageButton>(R.id.backButton).setOnClickListener { finish() }
        slideListButton.setOnClickListener { showSlidePicker() }
        counterPill.setOnClickListener { showJumpDialog() }
        prevButton.setOnClickListener { goToSlide(currentSlide - 1) }
        nextButton.setOnClickListener { goToSlide(currentSlide + 1) }
        updateNavButtons()

        val dp = resources.displayMetrics.density
        gestureDetector = GestureDetector(
            this,
            object : GestureDetector.SimpleOnGestureListener() {
                override fun onFling(
                    e1: MotionEvent?,
                    e2: MotionEvent,
                    velocityX: Float,
                    velocityY: Float,
                ): Boolean {
                    if (touchStartedInHScroll || e1 == null || slideCount <= 1) return false
                    val dx = e2.x - e1.x
                    val dy = e2.y - e1.y
                    if (abs(dx) > 72 * dp && abs(dx) > abs(dy) * 1.5f && abs(velocityX) > 350f) {
                        if (dx < 0) goToSlide(currentSlide + 1) else goToSlide(currentSlide - 1)
                        return true
                    }
                    return false
                }
            },
        )

        slideScroll.setOnTouchListener { _, event ->
            if (event.actionMasked == MotionEvent.ACTION_DOWN) {
                touchStartedInHScroll = isPointInsideHorizontalScroll(slideCard, event.rawX, event.rawY)
            }
            gestureDetector.onTouchEvent(event)
            false
        }

        openPresentation()
    }

    private fun openPresentation() {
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
                val reportedSlides = opened.slideCount().toInt()

                if (reportedSlides > 0) {
                    val startIdx = initialSavedSlide.coerceIn(0, reportedSlides - 1)
                    val blocks = opened.readSlideBlocks(startIdx.toUInt())
                    val images = decodeSlideImages(blocks)
                    runOnUiThread {
                        if (isDestroyed || isFinishing) {
                            images.values.forEach { it.recycle() }
                            closeSessionAsync(opened)
                            return@runOnUiThread
                        }
                        session = opened
                        metadata = meta
                        slideCount = reportedSlides
                        currentSlide = startIdx
                        usingWindowFallback = false
                        ready = true
                        onPresentationLoaded(meta)
                        renderSlide(startIdx, blocks, images)
                    }
                } else if (meta.totalItems > 0uL) {
                    // Fallback for readers that expose sequential ContentBlocks with Page markers.
                    val readCount = meta.totalItems.toUInt().coerceAtMost(256u)
                    val win = opened.readWindow(0uL, readCount)
                    val pages = splitBlocksByPage(win.blocks)
                    val pageCount = pages.size.coerceAtLeast(1)
                    val startIdx = initialSavedSlide.coerceIn(0, pageCount - 1)
                    val images = decodeSlideImages(pages.getOrNull(startIdx).orEmpty())
                    runOnUiThread {
                        if (isDestroyed || isFinishing) {
                            images.values.forEach { it.recycle() }
                            closeSessionAsync(opened)
                            return@runOnUiThread
                        }
                        session = opened
                        metadata = meta
                        usingWindowFallback = true
                        fallbackBlocks.clear()
                        fallbackBlocks.addAll(win.blocks)
                        slideCount = pageCount
                        currentSlide = startIdx
                        ready = true
                        onPresentationLoaded(meta)
                        renderSlide(startIdx, pages.getOrNull(startIdx).orEmpty(), images)
                    }
                } else {
                    closeSessionAsync(opened)
                    runOnUiThread { showError("This presentation contains no readable slides.") }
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

    private fun onPresentationLoaded(meta: DocMetadata) {
        fileUriString?.let { uriStr ->
            RecentFilesStore.recordOpen(applicationContext, uriStr, meta.title, meta.displayLabel)
        }
        titleView.text = meta.title
        val sizeLabel = FileRouter.formatBytes(meta.fileSize.toLong())
        subtitleView.text = listOf(
            meta.displayLabel,
            "$slideCount ${if (slideCount == 1) "slide" else "slides"}",
            sizeLabel,
        ).filter { it.isNotBlank() }.joinToString(" · ")

        val warning = when {
            !meta.warning.isNullOrBlank() -> meta.warning
            meta.isLossy -> "Approximate slide layout: animations, themes, and exact positions are simplified."
            else -> "Approximate slide view: text, tables, and embedded images."
        }
        warningBanner.text = warning
        warningBanner.visibility = View.VISIBLE
        loadingView.visibility = View.GONE
        slideCard.visibility = View.VISIBLE
        counterPill.visibility = View.VISIBLE
    }

    private fun goToSlide(targetIdx: Int) {
        if (!ready || slideCount <= 0) return
        val clamped = targetIdx.coerceIn(0, slideCount - 1)
        if (clamped == currentSlide) return
        currentSlide = clamped
        updateNavButtons()
        loadingView.visibility = View.VISIBLE

        if (usingWindowFallback) {
            val pages = splitBlocksByPage(fallbackBlocks)
            val blocks = pages.getOrNull(clamped).orEmpty()
            ioExecutor.execute {
                val images = decodeSlideImages(blocks)
                runOnUiThread {
                    if (!isDestroyed && !isFinishing && currentSlide == clamped) {
                        loadingView.visibility = View.GONE
                        renderSlide(clamped, blocks, images)
                        saveCurrentSlide()
                    } else {
                        images.values.forEach { it.recycle() }
                    }
                }
            }
            return
        }

        val doc = session ?: return
        ioExecutor.execute {
            try {
                val blocks = doc.readSlideBlocks(clamped.toUInt())
                val images = decodeSlideImages(blocks)
                runOnUiThread {
                    if (isDestroyed || isFinishing || session !== doc || currentSlide != clamped) {
                        images.values.forEach { it.recycle() }
                        return@runOnUiThread
                    }
                    loadingView.visibility = View.GONE
                    renderSlide(clamped, blocks, images)
                    saveCurrentSlide()
                }
            } catch (t: Throwable) {
                runOnUiThread {
                    if (!isDestroyed && !isFinishing && currentSlide == clamped) {
                        loadingView.visibility = View.GONE
                        showError(FileRouter.formatError(t, "Could not load slide ${clamped + 1}."))
                    }
                }
            }
        }
    }

    private fun renderSlide(index: Int, blocks: List<ContentBlock>, decodedImages: Map<Int, Bitmap>) {
        errorView.visibility = View.GONE
        slideCard.visibility = View.VISIBLE
        slideCard.removeAllViews()
        slideScroll.scrollTo(0, 0)

        val dp = resources.displayMetrics.density
        val pageBlock = blocks.firstOrNull { it is ContentBlock.Page } as? ContentBlock.Page
        val slideTitle = pageBlock?.title?.takeIf { it.isNotBlank() }
        if (slideTitle != null) {
            knownSlideTitles[index] = slideTitle
        }

        val headerBadge = TextView(this).apply {
            text = if (slideTitle != null) "SLIDE ${index + 1} · $slideTitle" else "SLIDE ${index + 1}"
            textSize = 11f
            setTypeface(null, Typeface.BOLD)
            setTextColor(getColor(R.color.accent))
            setPadding(0, 0, 0, (10 * dp).toInt())
        }
        slideCard.addView(headerBadge)

        val divider = View(this).apply {
            setBackgroundColor(getColor(R.color.divider))
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                (1 * dp).toInt().coerceAtLeast(1),
            ).apply {
                bottomMargin = (12 * dp).toInt()
            }
        }
        slideCard.addView(divider)

        var renderedAny = false
        blocks.forEachIndexed { bIdx, block ->
            when (block) {
                is ContentBlock.Page -> Unit
                is ContentBlock.Text -> {
                    renderedAny = true
                    if (block.style == TextStyle.RULE) {
                        val rule = View(this).apply {
                            setBackgroundColor(getColor(R.color.divider))
                            layoutParams = LinearLayout.LayoutParams(
                                LinearLayout.LayoutParams.MATCH_PARENT,
                                (1 * dp).toInt().coerceAtLeast(1),
                            ).apply {
                                topMargin = (8 * dp).toInt()
                                bottomMargin = (8 * dp).toInt()
                            }
                        }
                        slideCard.addView(rule)
                    } else {
                        val tv = TextView(this).apply {
                            val isHeading = block.style == TextStyle.HEADING
                            val isList = block.style == TextStyle.LIST_ITEM
                            val isQuote = block.style == TextStyle.QUOTE
                            val isCode = block.style == TextStyle.CODE

                            typeface = if (isCode) Typeface.MONOSPACE else Typeface.SANS_SERIF
                            textSize = when {
                                isHeading -> 20f
                                isCode -> 13f
                                else -> 15.5f
                            }
                            setTypeface(typeface, if (isHeading) Typeface.BOLD else Typeface.NORMAL)
                            setTextColor(
                                getColor(if (isQuote) R.color.text_secondary else R.color.text_primary),
                            )
                            setLineSpacing(0f, 1.25f)
                            val rendered = ContentRenderer.buildSpannable(
                                this@SlidesViewerActivity,
                                block.text,
                                block.spans,
                            )
                            text = if (isList && !RichDocViewerActivity.startsWithBullet(block.text)) {
                                "•  $rendered"
                            } else {
                                rendered
                            }
                            layoutParams = LinearLayout.LayoutParams(
                                LinearLayout.LayoutParams.MATCH_PARENT,
                                LinearLayout.LayoutParams.WRAP_CONTENT,
                            ).apply {
                                leftMargin = if (isList) (10 * dp).toInt() else 0
                                bottomMargin = ((if (isHeading) 10 else 6) * dp).toInt()
                            }
                        }
                        slideCard.addView(tv)
                    }
                }
                is ContentBlock.Table -> {
                    renderedAny = true
                    val table = ContentRenderer.buildTableView(this, block.headers, block.rows, 14f)
                    val lp = LinearLayout.LayoutParams(
                        LinearLayout.LayoutParams.MATCH_PARENT,
                        LinearLayout.LayoutParams.WRAP_CONTENT,
                    ).apply {
                        topMargin = (6 * dp).toInt()
                        bottomMargin = (8 * dp).toInt()
                    }
                    slideCard.addView(table, lp)
                }
                is ContentBlock.Image -> {
                    renderedAny = true
                    val bmp = decodedImages[bIdx]
                    if (bmp != null && !bmp.isRecycled) {
                        val maxW = (resources.displayMetrics.widthPixels - (60 * dp).toInt()).coerceAtLeast(1)
                        val img = ImageView(this).apply {
                            adjustViewBounds = true
                            scaleType = ImageView.ScaleType.FIT_CENTER
                            maxHeight = (360 * dp).toInt()
                            setImageBitmap(bmp)
                            layoutParams = LinearLayout.LayoutParams(
                                LinearLayout.LayoutParams.WRAP_CONTENT,
                                LinearLayout.LayoutParams.WRAP_CONTENT,
                            ).apply {
                                gravity = Gravity.CENTER_HORIZONTAL
                                topMargin = (6 * dp).toInt()
                                bottomMargin = (4 * dp).toInt()
                            }
                        }
                        RichDocViewerActivity.applyImageSize(img, bmp, maxW)
                        slideCard.addView(img)
                    }
                    block.alt?.takeIf { it.isNotBlank() }?.let { alt ->
                        val cap = TextView(this).apply {
                            text = alt
                            textSize = 11.5f
                            gravity = Gravity.CENTER
                            setTextColor(getColor(R.color.text_secondary))
                            layoutParams = LinearLayout.LayoutParams(
                                LinearLayout.LayoutParams.MATCH_PARENT,
                                LinearLayout.LayoutParams.WRAP_CONTENT,
                            ).apply {
                                bottomMargin = (8 * dp).toInt()
                            }
                        }
                        slideCard.addView(cap)
                    }
                }
            }
        }

        if (!renderedAny) {
            val emptyNote = TextView(this).apply {
                text = "This slide contains no extractable text or images."
                textSize = 14f
                setTextColor(getColor(R.color.text_secondary))
                gravity = Gravity.CENTER
                setPadding(0, (32 * dp).toInt(), 0, (32 * dp).toInt())
            }
            slideCard.addView(emptyNote)
        }

        counterPill.text = "${index + 1} / $slideCount"
        updateNavButtons()
    }

    private fun decodeSlideImages(blocks: List<ContentBlock>): Map<Int, Bitmap> {
        val dp = resources.displayMetrics.density
        val maxW = (resources.displayMetrics.widthPixels - (64 * dp).toInt()).coerceIn(240, 1400)
        val maxH = (600 * dp).toInt().coerceIn(280, 1200)
        val result = HashMap<Int, Bitmap>()
        blocks.forEachIndexed { idx, block ->
            if (block is ContentBlock.Image) {
                RichDocViewerActivity.decodeSampledBitmap(block.data, maxW, maxH)?.let { bmp ->
                    result[idx] = bmp
                }
            }
        }
        return result
    }

    private fun updateNavButtons() {
        val canPrev = slideCount > 0 && currentSlide > 0
        val canNext = slideCount > 0 && currentSlide < slideCount - 1
        prevButton.isEnabled = canPrev
        prevButton.alpha = if (canPrev) 1f else 0.35f
        nextButton.isEnabled = canNext
        nextButton.alpha = if (canNext) 1f else 0.35f
    }

    private fun showSlidePicker() {
        if (slideCount <= 1) return
        val items = Array(slideCount) { idx ->
            val known = knownSlideTitles[idx]
            if (known != null) "Slide ${idx + 1}: $known" else "Slide ${idx + 1}"
        }
        AlertDialog.Builder(this)
            .setTitle("Slides ($slideCount)")
            .setItems(items) { _, which -> goToSlide(which) }
            .setNegativeButton("Close", null)
            .show()
    }

    private fun showJumpDialog() {
        if (slideCount <= 1) return
        val input = EditText(this).apply {
            inputType = InputType.TYPE_CLASS_NUMBER
            hint = "1 – $slideCount"
        }
        AlertDialog.Builder(this)
            .setTitle("Jump to slide")
            .setView(input)
            .setPositiveButton("Go") { _, _ ->
                val target = input.text.toString().toIntOrNull() ?: return@setPositiveButton
                goToSlide(target - 1)
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun saveCurrentSlide() {
        if (!ready) return
        val uriStr = fileUriString ?: return
        RecentFilesStore.updatePosition(
            context = applicationContext,
            uri = uriStr,
            position = currentSlide.toLong(),
            displayName = metadata?.title,
            formatLabel = metadata?.displayLabel,
        )
    }

    private fun showError(msg: String) {
        loadingView.visibility = View.GONE
        slideCard.visibility = View.GONE
        warningBanner.visibility = View.GONE
        if (!ready) {
            slideListButton.visibility = View.GONE
            prevButton.visibility = View.GONE
            nextButton.visibility = View.GONE
            counterPill.visibility = View.GONE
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
        saveCurrentSlide()
        super.onPause()
    }

    override fun onDestroy() {
        val toClose = session
        session = null
        closeSessionAsync(toClose)
        ioExecutor.shutdown()
        super.onDestroy()
    }

    companion object {
        private fun splitBlocksByPage(blocks: List<ContentBlock>): List<List<ContentBlock>> {
            if (blocks.isEmpty()) return emptyList()
            val pages = mutableListOf<MutableList<ContentBlock>>()
            var current = mutableListOf<ContentBlock>()
            for (block in blocks) {
                if (block is ContentBlock.Page && current.isNotEmpty()) {
                    pages.add(current)
                    current = mutableListOf()
                }
                current.add(block)
            }
            if (current.isNotEmpty()) pages.add(current)
            return pages
        }

        private fun isPointInsideHorizontalScroll(view: View, rawX: Float, rawY: Float): Boolean {
            if (view is HorizontalScrollView &&
                (view.canScrollHorizontally(1) || view.canScrollHorizontally(-1))
            ) {
                val loc = IntArray(2)
                view.getLocationOnScreen(loc)
                if (rawX >= loc[0] && rawX <= loc[0] + view.width &&
                    rawY >= loc[1] && rawY <= loc[1] + view.height
                ) {
                    return true
                }
            }
            if (view is ViewGroup) {
                for (i in 0 until view.childCount) {
                    if (isPointInsideHorizontalScroll(view.getChildAt(i), rawX, rawY)) return true
                }
            }
            return false
        }
    }
}
