package com.docsview.app

import android.content.Context
import android.graphics.Typeface
import android.text.Spannable
import android.text.SpannableString
import android.text.style.BackgroundColorSpan
import android.text.style.ForegroundColorSpan
import android.text.style.StyleSpan
import android.text.style.TypefaceSpan
import android.text.style.UnderlineSpan
import android.view.View
import android.widget.HorizontalScrollView
import android.widget.TableLayout
import android.widget.TableRow
import android.widget.TextView
import com.docsview.core.SpanKind
import com.docsview.core.TextSpan

/**
 * Shared rendering helpers for the common Rust ContentBlock types (Text, Table, Image, Page).
 * Reused across Markdown/Code now and Spreadsheets/Word/Slides in later phases.
 */
object ContentRenderer {
    fun buildSpannable(context: Context, text: String, spans: List<TextSpan>): CharSequence {
        if (spans.isEmpty() || text.isEmpty()) return text
        val spannable = SpannableString(text)
        val maxLen = text.length

        for (span in spans) {
            val start = span.start.toInt().coerceIn(0, maxLen)
            val end = span.end.toInt().coerceIn(start, maxLen)
            if (end <= start) continue

            when (span.kind) {
                SpanKind.BOLD -> spannable.setSpan(
                    StyleSpan(Typeface.BOLD),
                    start,
                    end,
                    Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                )
                SpanKind.ITALIC -> spannable.setSpan(
                    StyleSpan(Typeface.ITALIC),
                    start,
                    end,
                    Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                )
                SpanKind.UNDERLINE -> spannable.setSpan(
                    UnderlineSpan(),
                    start,
                    end,
                    Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                )
                SpanKind.CODE -> {
                    spannable.setSpan(
                        TypefaceSpan("monospace"),
                        start,
                        end,
                        Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                    )
                    spannable.setSpan(
                        BackgroundColorSpan(context.getColor(R.color.bg_code)),
                        start,
                        end,
                        Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                    )
                }
                SpanKind.LINK -> {
                    spannable.setSpan(
                        ForegroundColorSpan(context.getColor(R.color.syn_link)),
                        start,
                        end,
                        Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                    )
                    spannable.setSpan(
                        UnderlineSpan(),
                        start,
                        end,
                        Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                    )
                }
                SpanKind.KEYWORD -> spannable.setSpan(
                    ForegroundColorSpan(context.getColor(R.color.syn_keyword)),
                    start,
                    end,
                    Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                )
                SpanKind.STRING_LIT -> spannable.setSpan(
                    ForegroundColorSpan(context.getColor(R.color.syn_string)),
                    start,
                    end,
                    Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                )
                SpanKind.COMMENT -> {
                    spannable.setSpan(
                        ForegroundColorSpan(context.getColor(R.color.syn_comment)),
                        start,
                        end,
                        Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                    )
                    spannable.setSpan(
                        StyleSpan(Typeface.ITALIC),
                        start,
                        end,
                        Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                    )
                }
                SpanKind.NUMBER -> spannable.setSpan(
                    ForegroundColorSpan(context.getColor(R.color.syn_number)),
                    start,
                    end,
                    Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                )
                SpanKind.TYPE_NAME -> spannable.setSpan(
                    ForegroundColorSpan(context.getColor(R.color.syn_type)),
                    start,
                    end,
                    Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                )
                SpanKind.PREPROCESSOR -> spannable.setSpan(
                    ForegroundColorSpan(context.getColor(R.color.syn_preproc)),
                    start,
                    end,
                    Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                )
                SpanKind.OPERATOR,
                SpanKind.HEADING_MARKER,
                -> spannable.setSpan(
                    ForegroundColorSpan(context.getColor(R.color.text_secondary)),
                    start,
                    end,
                    Spannable.SPAN_EXCLUSIVE_EXCLUSIVE,
                )
            }
        }
        return spannable
    }

    fun buildTableView(
        context: Context,
        headers: List<String>,
        rows: List<List<String>>,
        textSizeSp: Float,
    ): View {
        val dp = context.resources.displayMetrics.density
        val padH = (10 * dp).toInt()
        val padV = (7 * dp).toInt()

        val table = TableLayout(context).apply {
            setBackgroundColor(context.getColor(R.color.divider))
            setPadding((1 * dp).toInt(), (1 * dp).toInt(), (1 * dp).toInt(), (1 * dp).toInt())
        }

        if (headers.isNotEmpty()) {
            val headerRow = TableRow(context)
            headers.forEach { cellText ->
                val tv = TextView(context).apply {
                    text = cellText
                    textSize = (textSizeSp - 1f).coerceAtLeast(11f)
                    setTypeface(null, Typeface.BOLD)
                    setTextColor(context.getColor(R.color.text_primary))
                    setBackgroundColor(context.getColor(R.color.bg_chip))
                    setPadding(padH, padV, padH, padV)
                }
                val lp = TableRow.LayoutParams().apply {
                    setMargins(0, 0, (1 * dp).toInt(), (1 * dp).toInt())
                }
                headerRow.addView(tv, lp)
            }
            table.addView(headerRow)
        }

        rows.forEachIndexed { idx, row ->
            val tr = TableRow(context)
            val rowBg = context.getColor(if (idx % 2 == 0) R.color.bg_surface else R.color.bg_canvas)
            row.forEach { cellText ->
                val tv = TextView(context).apply {
                    text = cellText
                    textSize = (textSizeSp - 1f).coerceAtLeast(11f)
                    setTextColor(context.getColor(R.color.text_primary))
                    setBackgroundColor(rowBg)
                    setPadding(padH, padV, padH, padV)
                }
                val lp = TableRow.LayoutParams().apply {
                    setMargins(0, 0, (1 * dp).toInt(), (1 * dp).toInt())
                }
                tr.addView(tv, lp)
            }
            table.addView(tr)
        }

        return HorizontalScrollView(context).apply {
            isHorizontalScrollBarEnabled = true
            setPadding((14 * dp).toInt(), (6 * dp).toInt(), (14 * dp).toInt(), (6 * dp).toInt())
            addView(table)
        }
    }
}
