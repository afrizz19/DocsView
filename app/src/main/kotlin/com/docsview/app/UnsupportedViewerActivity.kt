package com.docsview.app

import android.app.Activity
import android.os.Bundle
import android.widget.ImageButton
import android.widget.TextView

/** Displays clear feedback for future-phase formats or unrecognized/damaged files. */
class UnsupportedViewerActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_route_info)
        FileRouter.applySystemBarInsets(
            root = findViewById(R.id.routeInfoRoot),
            topBar = findViewById(R.id.topBar),
        )
        findViewById<ImageButton>(R.id.backButton).setOnClickListener { finish() }

        val name = intent.getStringExtra(FileRouter.EXTRA_FILE_NAME) ?: "File"
        val size = FileRouter.formatBytes(intent.getLongExtra(FileRouter.EXTRA_SIZE_BYTES, -1L))
        val format = intent.getStringExtra(FileRouter.EXTRA_FORMAT_LABEL) ?: "Unknown Format"
        val mime = intent.getStringExtra(FileRouter.EXTRA_MIME_TYPE) ?: "none"
        val phase = intent.getStringExtra(FileRouter.EXTRA_PLANNED_PHASE)
        val route = intent.getStringExtra(FileRouter.EXTRA_ROUTE) ?: "UNSUPPORTED"
        val reason = intent.getStringExtra(FileRouter.EXTRA_REASON) ?: ""

        findViewById<TextView>(R.id.headerTitle).text = name
        findViewById<TextView>(R.id.formatBadge).text =
            if (phase != null) "$format · $phase" else format
        findViewById<TextView>(R.id.infoTitle).text =
            if (phase != null) "Detected, viewer coming in $phase" else "Cannot preview this file"
        findViewById<TextView>(R.id.infoBody).text =
            if (phase != null) {
                "Docs View recognized this file and routed it to the $route slot. Support for this format is planned in $phase."
            } else {
                "This file does not match any supported document signature or text format, or it may be damaged."
            }
        findViewById<TextView>(R.id.infoDetails).text =
            "File: $name\nSize: $size\nMIME: $mime\nRoute: $route\nDetected by: $reason"
    }
}
