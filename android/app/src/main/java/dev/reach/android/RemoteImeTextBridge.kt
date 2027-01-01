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
 * Pure-Kotlin shadow buffer bridging Android's [android.view.inputmethod.InputConnection]
 * composing/autocorrect/swipe protocol to remote desktop Backspace + Unicode text injection.
 *
 * The remote caret is always modeled at the end of [buffer]. When a keyboard replaces the active
 * composing word (e.g. autocorrecting `"teh"` -> `"the "` or swipe-replacing a candidate), this
 * computes the longest common code-point-aligned prefix and emits only the minimal Backspace
 * count + new suffix.
 */
class RemoteImeTextBridge(private val maxBufferChars: Int = 256) {
    private val buffer = StringBuilder()
    private var composingStart: Int = -1
    private var composingEnd: Int = -1

    fun fullText(): String = buffer.toString()

    fun cursorPosition(): Int = buffer.length

    fun hasComposing(): Boolean = composingStart in 0 until composingEnd && composingEnd <= buffer.length

    fun reset() {
        buffer.setLength(0)
        composingStart = -1
        composingEnd = -1
    }

    fun getTextBeforeCursor(maxChars: Int): String {
        val n = maxChars.coerceAtLeast(0).coerceAtMost(buffer.length)
        return if (n == 0) "" else buffer.substring(buffer.length - n, buffer.length)
    }

    fun getTextAfterCursor(@Suppress("UNUSED_PARAMETER") maxChars: Int): String = ""

    fun getSelectedText(): String = ""

    fun onSetComposingText(next: String): List<ImeRemoteOp> {
        val ops = replaceActiveComposingWith(next)
        if (next.isEmpty()) {
            composingStart = -1
            composingEnd = -1
        } else {
            composingStart = (buffer.length - next.length).coerceAtLeast(0)
            composingEnd = buffer.length
        }
        trimFront()
        return ops
    }

    fun onCommitText(next: String): List<ImeRemoteOp> {
        val ops = replaceActiveComposingWith(next)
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
     * Supports Gboard/Samsung re-opening the immediately preceding word for autocorrect or
     * suggestion taps after backspacing into it. Only tail regions ending at the caret are valid.
     */
    fun onSetComposingRegion(start: Int, end: Int) {
        val s = minOf(start, end).coerceIn(0, buffer.length)
        val e = maxOf(start, end).coerceIn(0, buffer.length)
        if (e == buffer.length && s < e) {
            composingStart = s
            composingEnd = e
        } else {
            composingStart = -1
            composingEnd = -1
        }
    }

    fun onDeleteSurroundingText(beforeChars: Int, afterChars: Int): List<ImeRemoteOp> {
        composingStart = -1
        composingEnd = -1
        if (beforeChars <= 0 && afterChars <= 0) {
            return emptyList()
        }
        val ops = mutableListOf<ImeRemoteOp>()
        if (beforeChars > 0) {
            val actual = beforeChars.coerceAtMost(buffer.length)
            val tailStart = buffer.length - actual
            val deletedCodePoints = countCodePoints(buffer, tailStart, buffer.length)
            buffer.delete(tailStart, buffer.length)
            val extra = (beforeChars - actual).coerceAtLeast(0)
            val totalBackspaces = (deletedCodePoints + extra).coerceIn(0, 32)
            if (totalBackspaces > 0) {
                ops.add(ImeRemoteOp.Backspace(totalBackspaces))
            }
        }
        if (afterChars > 0) {
            ops.add(ImeRemoteOp.ForwardDelete(afterChars.coerceIn(1, 32)))
        }
        return ops
    }

    fun onDeleteSurroundingCodePoints(beforeCodePoints: Int, afterCodePoints: Int): List<ImeRemoteOp> {
        composingStart = -1
        composingEnd = -1
        if (beforeCodePoints <= 0 && afterCodePoints <= 0) {
            return emptyList()
        }
        val ops = mutableListOf<ImeRemoteOp>()
        if (beforeCodePoints > 0) {
            var remaining = beforeCodePoints.coerceAtMost(32)
            var idx = buffer.length
            while (remaining > 0 && idx > 0) {
                idx -= if (idx >= 2 && buffer[idx - 1].isLowSurrogate() && buffer[idx - 2].isHighSurrogate()) 2 else 1
                remaining--
            }
            buffer.delete(idx, buffer.length)
            ops.add(ImeRemoteOp.Backspace(beforeCodePoints.coerceIn(1, 32)))
        }
        if (afterCodePoints > 0) {
            ops.add(ImeRemoteOp.ForwardDelete(afterCodePoints.coerceIn(1, 32)))
        }
        return ops
    }

    fun onBackspaceKey() {
        composingStart = -1
        composingEnd = -1
        if (buffer.isEmpty()) return
        val len = buffer.length
        val drop = if (len >= 2 && buffer[len - 1].isLowSurrogate() && buffer[len - 2].isHighSurrogate()) 2 else 1
        buffer.delete(len - drop, len)
    }

    private fun replaceActiveComposingWith(next: String): List<ImeRemoteOp> {
        val prev = if (hasComposing()) {
            buffer.substring(composingStart, composingEnd)
        } else {
            ""
        }
        val prefix = commonCodePointPrefix(prev, next)
        val removedCp = countCodePoints(prev, prefix, prev.length)
        val added = next.substring(prefix)

        if (hasComposing()) {
            buffer.replace(composingStart, composingEnd, next)
        } else {
            buffer.append(next)
        }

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
}
