package dev.reach.android

import kotlin.math.min

/**
 * Remote editing operations emitted by [RemoteImeTextBridge] when the Android soft keyboard
 * (Gboard, Samsung Keyboard, SwiftKey, etc.) composes, autocorrects, swipes, or deletes text.
 */
sealed class ImeRemoteOp {
    data class Backspace(val count: Int) : ImeRemoteOp()
    data class ForwardDelete(val count: Int) : ImeRemoteOp()
    data class Text(val value: String) : ImeRemoteOp()
}

/**
 * Slice returned to Android 12+ [android.view.inputmethod.SurroundingText].
 */
data class SurroundingSlice(
    val text: String,
    val selectionStart: Int,
    val selectionEnd: Int,
    val offset: Int,
)

/**
 * Pure-Kotlin shadow buffer bridging Android's [android.view.inputmethod.InputConnection]
 * composing/autocorrect/swipe protocol to remote desktop Backspace + Unicode text injection.
 *
 * The remote caret is modeled at the end of [buffer], while active composing spans, tail
 * selections (e.g. swipe-backspace undo or word selection before trailing space), and API 34+
 * `replaceText` edits within [MAX_REWRITE_SUFFIX] characters of the end are diffed into minimal
 * code-point-aligned Backspace + Unicode text operations.
 */
class RemoteImeTextBridge(private val maxBufferChars: Int = 2048) {
    private val buffer = StringBuilder()
    private var composingStart: Int = -1
    private var composingEnd: Int = -1
    private var selectionStart: Int = 0
    private var selectionEnd: Int = 0

    fun fullText(): String = buffer.toString()

    fun cursorPosition(): Int = selectionEnd

    fun selectionStart(): Int = selectionStart

    fun selectionEnd(): Int = selectionEnd

    fun hasSelection(): Boolean = selectionStart in 0 until selectionEnd && selectionEnd <= buffer.length

    fun hasComposing(): Boolean = composingStart in 0 until composingEnd && composingEnd <= buffer.length

    fun composingStart(): Int = if (hasComposing()) composingStart else -1

    fun composingEnd(): Int = if (hasComposing()) composingEnd else -1

    fun reset() {
        buffer.setLength(0)
        composingStart = -1
        composingEnd = -1
        selectionStart = 0
        selectionEnd = 0
    }

    fun getTextBeforeCursor(maxChars: Int): String {
        val anchor = selectionStart.coerceIn(0, buffer.length)
        val n = maxChars.coerceAtLeast(0).coerceAtMost(anchor)
        return if (n == 0) "" else buffer.substring(anchor - n, anchor)
    }

    fun getTextAfterCursor(maxChars: Int): String {
        val anchor = selectionEnd.coerceIn(0, buffer.length)
        val n = maxChars.coerceAtLeast(0).coerceAtMost(buffer.length - anchor)
        return if (n == 0) "" else buffer.substring(anchor, anchor + n)
    }

    fun getSelectedText(): String =
        if (hasSelection()) buffer.substring(selectionStart, selectionEnd) else ""

    fun getSurroundingSlice(beforeChars: Int, afterChars: Int): SurroundingSlice {
        val before = beforeChars.coerceAtLeast(0)
        val after = afterChars.coerceAtLeast(0)
        val selStart = selectionStart.coerceIn(0, buffer.length)
        val selEnd = selectionEnd.coerceIn(selStart, buffer.length)
        val sliceStart = (selStart - before).coerceAtLeast(0)
        val sliceEnd = (selEnd + after).coerceAtMost(buffer.length)
        return SurroundingSlice(
            text = buffer.substring(sliceStart, sliceEnd),
            selectionStart = selStart - sliceStart,
            selectionEnd = selEnd - sliceStart,
            offset = sliceStart,
        )
    }

    fun onSetSelection(start: Int, end: Int) {
        composingStart = -1
        composingEnd = -1
        val s = minOf(start, end).coerceIn(0, buffer.length)
        val e = maxOf(start, end).coerceIn(0, buffer.length)
        if (s < e && buffer.length - e <= MAX_REWRITE_SUFFIX) {
            selectionStart = s
            selectionEnd = e
        } else {
            selectionStart = buffer.length
            selectionEnd = buffer.length
        }
    }

    fun onSetComposingText(next: String): List<ImeRemoteOp> {
        val (targetStart, targetEnd) = activeReplacementRange()
        val ops = replaceRangeWith(targetStart, targetEnd, next)
        if (next.isEmpty()) {
            composingStart = -1
            composingEnd = -1
        } else {
            composingStart = targetStart.coerceIn(0, buffer.length)
            composingEnd = (targetStart + next.length).coerceIn(composingStart, buffer.length)
        }
        trimFront()
        return ops
    }

    fun onCommitText(next: String): List<ImeRemoteOp> {
        val (targetStart, targetEnd) = activeReplacementRange()
        val ops = replaceRangeWith(targetStart, targetEnd, next)
        composingStart = -1
        composingEnd = -1
        trimFront()
        return ops
    }

    fun onFinishComposingText() {
        composingStart = -1
        composingEnd = -1
    }

    /**
     * Supports Android 14+ (API 34) `InputConnection.replaceText` used by Gboard Glide Typing,
     * suggestion-strip swaps, and swipe undo.
     */
    fun onReplaceText(start: Int, end: Int, replacement: String): List<ImeRemoteOp> {
        composingStart = -1
        composingEnd = -1
        val s = minOf(start, end).coerceIn(0, buffer.length)
        val e = maxOf(start, end).coerceIn(0, buffer.length)
        val ops = if (buffer.length - e <= MAX_REWRITE_SUFFIX) {
            replaceRangeWith(s, e, replacement)
        } else {
            // Far-back stale offset from IME: append replacement safely without corrupting tail.
            selectionStart = buffer.length
            selectionEnd = buffer.length
            if (replacement.isNotEmpty()) {
                buffer.append(replacement)
                selectionStart = buffer.length
                selectionEnd = buffer.length
                listOf(ImeRemoteOp.Text(replacement))
            } else {
                emptyList()
            }
        }
        trimFront()
        return ops
    }

    /**
     * Supports Gboard/Samsung re-opening the immediately preceding word (including right before a
     * trailing space or punctuation) for autocorrect, swipe edits, or suggestion taps.
     */
    fun onSetComposingRegion(start: Int, end: Int) {
        val s = minOf(start, end).coerceIn(0, buffer.length)
        val e = maxOf(start, end).coerceIn(0, buffer.length)
        if (s < e && buffer.length - e <= MAX_REWRITE_SUFFIX) {
            composingStart = s
            composingEnd = e
        } else {
            composingStart = -1
            composingEnd = -1
        }
        selectionStart = buffer.length
        selectionEnd = buffer.length
    }

    fun onDeleteSelection(): List<ImeRemoteOp> {
        if (!hasSelection()) return emptyList()
        composingStart = -1
        composingEnd = -1
        val ops = replaceRangeWith(selectionStart, selectionEnd, "")
        trimFront()
        return ops
    }

    fun onDeleteSurroundingText(beforeChars: Int, afterChars: Int): List<ImeRemoteOp> {
        composingStart = -1
        composingEnd = -1
        if (beforeChars <= 0 && afterChars <= 0) {
            return emptyList()
        }
        if (hasSelection()) {
            val ops = mutableListOf<ImeRemoteOp>()
            if (beforeChars > 0) {
                val delStart = (selectionStart - beforeChars).coerceAtLeast(0)
                val delLen = selectionStart - delStart
                if (delLen > 0) {
                    val savedSelStart = delStart
                    val savedSelEnd = (selectionEnd - delLen).coerceAtLeast(savedSelStart)
                    ops.addAll(replaceRangeWith(delStart, selectionStart, ""))
                    selectionStart = savedSelStart.coerceIn(0, buffer.length)
                    selectionEnd = savedSelEnd.coerceIn(selectionStart, buffer.length)
                }
            }
            if (afterChars > 0) {
                ops.add(ImeRemoteOp.ForwardDelete(afterChars.coerceIn(1, MAX_DELETE_COUNT)))
            }
            return ops
        }
        val ops = mutableListOf<ImeRemoteOp>()
        if (beforeChars > 0) {
            val actual = beforeChars.coerceAtMost(buffer.length)
            val tailStart = buffer.length - actual
            val deletedCodePoints = countCodePoints(buffer, tailStart, buffer.length)
            buffer.delete(tailStart, buffer.length)
            val extra = (beforeChars - actual).coerceAtLeast(0)
            val totalBackspaces = (deletedCodePoints + extra).coerceIn(0, MAX_DELETE_COUNT)
            if (totalBackspaces > 0) {
                ops.add(ImeRemoteOp.Backspace(totalBackspaces))
            }
        }
        if (afterChars > 0) {
            ops.add(ImeRemoteOp.ForwardDelete(afterChars.coerceIn(1, MAX_DELETE_COUNT)))
        }
        selectionStart = buffer.length
        selectionEnd = buffer.length
        return ops
    }

    fun onDeleteSurroundingCodePoints(beforeCodePoints: Int, afterCodePoints: Int): List<ImeRemoteOp> {
        composingStart = -1
        composingEnd = -1
        if (beforeCodePoints <= 0 && afterCodePoints <= 0) {
            return emptyList()
        }
        val ops = mutableListOf<ImeRemoteOp>()
        if (hasSelection()) {
            if (beforeCodePoints > 0) {
                var remaining = beforeCodePoints.coerceAtMost(MAX_DELETE_COUNT)
                var idx = selectionStart
                while (remaining > 0 && idx > 0) {
                    idx -= if (idx >= 2 && buffer[idx - 1].isLowSurrogate() && buffer[idx - 2].isHighSurrogate()) 2 else 1
                    remaining--
                }
                val delLen = selectionStart - idx
                if (delLen > 0) {
                    val savedSelStart = idx
                    val savedSelEnd = (selectionEnd - delLen).coerceAtLeast(savedSelStart)
                    ops.addAll(replaceRangeWith(idx, selectionStart, ""))
                    selectionStart = savedSelStart.coerceIn(0, buffer.length)
                    selectionEnd = savedSelEnd.coerceIn(selectionStart, buffer.length)
                }
            }
            if (afterCodePoints > 0) {
                ops.add(ImeRemoteOp.ForwardDelete(afterCodePoints.coerceIn(1, MAX_DELETE_COUNT)))
            }
            return ops
        }
        if (beforeCodePoints > 0) {
            var remaining = beforeCodePoints.coerceAtMost(MAX_DELETE_COUNT)
            var idx = buffer.length
            while (remaining > 0 && idx > 0) {
                idx -= if (idx >= 2 && buffer[idx - 1].isLowSurrogate() && buffer[idx - 2].isHighSurrogate()) 2 else 1
                remaining--
            }
            buffer.delete(idx, buffer.length)
            ops.add(ImeRemoteOp.Backspace(beforeCodePoints.coerceIn(1, MAX_DELETE_COUNT)))
        }
        if (afterCodePoints > 0) {
            ops.add(ImeRemoteOp.ForwardDelete(afterCodePoints.coerceIn(1, MAX_DELETE_COUNT)))
        }
        selectionStart = buffer.length
        selectionEnd = buffer.length
        return ops
    }

    /**
     * Mirrors printable key events (such as `KEYCODE_SPACE`) routed through `sendKeyEvent` so
     * `getTextBeforeCursor` / `getSurroundingSlice` stay accurate for auto-spacing without
     * emitting duplicate remote text operations.
     */
    fun onExternalCommittedText(text: String) {
        if (text.isEmpty()) return
        composingStart = -1
        composingEnd = -1
        if (hasSelection() && selectionEnd == buffer.length) {
            buffer.replace(selectionStart, selectionEnd, text)
        } else {
            buffer.append(text)
        }
        selectionStart = buffer.length
        selectionEnd = buffer.length
        trimFront()
    }

    fun onBackspaceKey() {
        composingStart = -1
        composingEnd = -1
        selectionStart = buffer.length
        selectionEnd = buffer.length
        if (buffer.isEmpty()) return
        val len = buffer.length
        val drop = if (len >= 2 && buffer[len - 1].isLowSurrogate() && buffer[len - 2].isHighSurrogate()) 2 else 1
        buffer.delete(len - drop, len)
        selectionStart = buffer.length
        selectionEnd = buffer.length
    }

    private fun activeReplacementRange(): Pair<Int, Int> = when {
        hasComposing() -> composingStart to composingEnd
        hasSelection() -> selectionStart to selectionEnd
        else -> buffer.length to buffer.length
    }

    private fun replaceRangeWith(start: Int, end: Int, next: String): List<ImeRemoteOp> {
        val safeStart = start.coerceIn(0, buffer.length)
        val safeEnd = end.coerceIn(safeStart, buffer.length)
        val oldTail = buffer.substring(safeStart, buffer.length)
        val suffix = buffer.substring(safeEnd, buffer.length)
        val newTail = next + suffix
        val prefix = commonCodePointPrefix(oldTail, newTail)
        val removedCp = countCodePoints(oldTail, prefix, oldTail.length)
        val added = newTail.substring(prefix)

        buffer.replace(safeStart, buffer.length, newTail)
        selectionStart = buffer.length
        selectionEnd = buffer.length

        val ops = mutableListOf<ImeRemoteOp>()
        if (removedCp > 0) {
            ops.add(ImeRemoteOp.Backspace(removedCp))
        }
        if (added.isNotEmpty()) {
            ops.add(ImeRemoteOp.Text(added))
        }
        return ops
    }

    private fun trimFront() {
        val excess = buffer.length - maxBufferChars
        if (excess <= 0) return
        var drop = excess
        if (drop < buffer.length && buffer[drop].isLowSurrogate() && buffer[drop - 1].isHighSurrogate()) {
            drop++
        }
        buffer.delete(0, drop)
        if (composingStart >= 0) {
            composingStart = (composingStart - drop).coerceAtLeast(0)
            composingEnd = (composingEnd - drop).coerceAtLeast(composingStart)
            if (composingStart == composingEnd) {
                composingStart = -1
                composingEnd = -1
            }
        }
        selectionStart = (selectionStart - drop).coerceIn(0, buffer.length)
        selectionEnd = (selectionEnd - drop).coerceIn(selectionStart, buffer.length)
    }

    private fun commonCodePointPrefix(a: String, b: String): Int {
        val limit = min(a.length, b.length)
        var i = 0
        while (i < limit && a[i] == b[i]) {
            i++
        }
        // Never split a UTF-16 surrogate pair across prefix/suffix.
        if (i > 0 && a[i - 1].isHighSurrogate() &&
            ((i < a.length && a[i].isLowSurrogate()) || (i < b.length && b[i].isLowSurrogate()))
        ) {
            i--
        }
        return i
    }

    private fun countCodePoints(seq: CharSequence, start: Int, end: Int): Int {
        var count = 0
        var i = start
        while (i < end) {
            val ch = seq[i]
            if (ch.isHighSurrogate() && i + 1 < end && seq[i + 1].isLowSurrogate()) {
                i += 2
            } else {
                i += 1
            }
            count++
        }
        return count
    }

    companion object {
        private const val MAX_REWRITE_SUFFIX = 32
        private const val MAX_DELETE_COUNT = 256
    }
}
