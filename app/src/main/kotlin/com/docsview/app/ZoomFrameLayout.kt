package com.docsview.app

import android.content.Context
import android.util.AttributeSet
import android.view.GestureDetector
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.widget.FrameLayout

/**
 * Lightweight pinch-to-zoom, double-tap zoom, and horizontal pan wrapper around a vertical
 * RecyclerView so normal 1x vertical flinging has zero gesture interference.
 */
class ZoomFrameLayout @JvmOverloads constructor(
    context: Context,
    attrs: AttributeSet? = null,
) : FrameLayout(context, attrs) {

    var onScaleSettled: ((Float) -> Unit)? = null

    private var scaleFactor = 1f
    private var translateX = 0f
    private var lastTouchX = 0f
    private var isPanning = false
    private val minScale = 1f
    private val maxScale = 4f

    private val scaleDetector = ScaleGestureDetector(
        context,
        object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScale(detector: ScaleGestureDetector): Boolean {
                val next = (scaleFactor * detector.scaleFactor).coerceIn(minScale, maxScale)
                if (next != scaleFactor) {
                    scaleFactor = next
                    applyTransform()
                }
                return true
            }

            override fun onScaleEnd(detector: ScaleGestureDetector) {
                if (scaleFactor < 1.05f) {
                    scaleFactor = 1f
                    translateX = 0f
                    applyTransform()
                }
                onScaleSettled?.invoke(scaleFactor)
            }
        },
    )

    private val gestureDetector = GestureDetector(
        context,
        object : GestureDetector.SimpleOnGestureListener() {
            override fun onDoubleTap(e: MotionEvent): Boolean {
                if (scaleFactor > 1.2f) {
                    scaleFactor = 1f
                    translateX = 0f
                } else {
                    scaleFactor = 2.2f
                    val centerOffset = (width / 2f) - e.x
                    translateX = centerOffset * (scaleFactor - 1f)
                }
                applyTransform()
                onScaleSettled?.invoke(scaleFactor)
                return true
            }
        },
    )

    override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
        scaleDetector.onTouchEvent(ev)
        gestureDetector.onTouchEvent(ev)

        if (scaleFactor > 1.02f) {
            when (ev.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    lastTouchX = ev.x
                    isPanning = false
                }
                MotionEvent.ACTION_MOVE -> {
                    if (!scaleDetector.isInProgress) {
                        val dx = ev.x - lastTouchX
                        lastTouchX = ev.x
                        if (kotlin.math.abs(dx) > 1f) {
                            translateX += dx
                            applyTransform()
                            isPanning = true
                        }
                    }
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    isPanning = false
                }
            }
        } else if (ev.actionMasked == MotionEvent.ACTION_UP && isPanning) {
            isPanning = false
        }

        // Let RecyclerView handle vertical scroll even when zoomed; swallow only multi-pointer pinch.
        return if (scaleDetector.isInProgress) true else super.dispatchTouchEvent(ev)
    }

    private fun applyTransform() {
        val child = getChildAt(0) ?: return
        val maxShift = ((width * (scaleFactor - 1f)) / 2f).coerceAtLeast(0f)
        translateX = translateX.coerceIn(-maxShift, maxShift)
        child.scaleX = scaleFactor
        child.scaleY = scaleFactor
        child.translationX = translateX
    }
}
