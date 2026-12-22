package com.docsview.app

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import java.util.concurrent.Executors

/**
 * Receives external ACTION_VIEW ("Open with") intents, detects file type via
 * Rust using only the leading header bytes, and forwards directly to the right viewer.
 */
class ViewerDispatchActivity : Activity() {
    private val ioExecutor = Executors.newSingleThreadExecutor()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val uri = intent?.data
        if (uri == null) {
            openHomeWithError(getString(R.string.error_no_uri))
            return
        }

        val mime = intent?.type
        ioExecutor.execute {
            val nextIntent = try {
                val info = FileRouter.inspect(applicationContext, uri, mime)
                FileRouter.buildViewerIntent(this, info)
            } catch (t: Throwable) {
                Intent(this, MainActivity::class.java).apply {
                    putExtra(MainActivity.EXTRA_ERROR, t.message ?: getString(R.string.error_open_failed))
                }
            }

            runOnUiThread {
                try {
                    startActivity(nextIntent)
                } catch (t: Throwable) {
                    openHomeWithError(t.message ?: getString(R.string.error_open_failed))
                    return@runOnUiThread
                }
                finish()
            }
        }
    }

    override fun onDestroy() {
        ioExecutor.shutdown()
        super.onDestroy()
    }

    private fun openHomeWithError(message: String) {
        startActivity(
            Intent(this, MainActivity::class.java).apply {
                putExtra(MainActivity.EXTRA_ERROR, message)
            },
        )
        finish()
    }
}
