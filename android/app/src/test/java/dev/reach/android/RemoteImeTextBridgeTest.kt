package dev.reach.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class RemoteImeTextBridgeTest {

    @Test
    fun autocorrectOnCommitReplacesOnlyChangedSuffix() {
        val b = RemoteImeTextBridge()
        assertEquals(listOf(ImeRemoteOp.Text("teh")), b.onSetComposingText("teh"))
        assertTrue(b.hasComposing())
        assertEquals("teh", b.getTextBeforeCursor(10))

        // Gboard autocorrects "teh" -> "the " on spacebar.
        val ops = b.onCommitText("the ")
        assertEquals(
            listOf(ImeRemoteOp.Backspace(2), ImeRemoteOp.Text("he ")),
            ops,
        )
        assertFalse(b.hasComposing())
        assertEquals("the ", b.fullText())
        assertEquals("the ", b.getTextBeforeCursor(10))
    }

    @Test
    fun swipeTypingAndSuggestionsExposeTextBeforeCursorAndReplaceTail() {
        val b = RemoteImeTextBridge()
        b.onCommitText("hello")
        assertEquals("hello", b.getTextBeforeCursor(5))
        assertEquals("lo", b.getTextBeforeCursor(2))
        assertEquals("", b.getTextAfterCursor(5))
        assertEquals("", b.getSelectedText())

        // Backspace into "hello" and Gboard re-opens composing region for suggestion tap.
        b.onSetComposingRegion(0, 5)
        assertTrue(b.hasComposing())
        val ops = b.onCommitText("Hello")
        assertEquals(
            listOf(ImeRemoteOp.Backspace(5), ImeRemoteOp.Text("Hello")),
            ops,
        )
        assertEquals("Hello", b.fullText())
    }

    @Test
    fun deleteSurroundingTextHandlesBatchReplacementAndZeroNoOp() {
        val b = RemoteImeTextBridge()
        b.onCommitText("wrld")
        assertEquals(emptyList<ImeRemoteOp>(), b.onDeleteSurroundingText(0, 0))
        assertEquals("wrld", b.fullText())

        // Gboard batch edit: delete "wrld", then commit "world ".
        val delOps = b.onDeleteSurroundingText(4, 0)
        assertEquals(listOf(ImeRemoteOp.Backspace(4)), delOps)
        val addOps = b.onCommitText("world ")
        assertEquals(listOf(ImeRemoteOp.Text("world ")), addOps)
        assertEquals("world ", b.fullText())

        // Deleting more than shadow buffer still emits backspaces for pre-existing desktop text.
        val overDel = b.onDeleteSurroundingText(10, 0)
        assertEquals(listOf(ImeRemoteOp.Backspace(10)), overDel)
        assertEquals("", b.fullText())
    }

    @Test
    fun emojiSurrogatePairsCountAsSingleCodePointBackspace() {
        val b = RemoteImeTextBridge()
        b.onSetComposingText("hi 🚀")
        val ops = b.onCommitText("hi ")
        assertEquals(listOf(ImeRemoteOp.Backspace(1)), ops)
        assertEquals("hi ", b.fullText())

        b.onCommitText("😀")
        b.onBackspaceKey()
        assertEquals("hi ", b.fullText())
    }

    @Test
    fun codePointDeletionAndResetWorkCleanly() {
        val b = RemoteImeTextBridge()
        b.onCommitText("a😀b")
        val ops = b.onDeleteSurroundingCodePoints(2, 0)
        assertEquals(listOf(ImeRemoteOp.Backspace(2)), ops)
        assertEquals("a", b.fullText())

        b.reset()
        assertEquals("", b.fullText())
        assertEquals(0, b.cursorPosition())
        assertFalse(b.hasComposing())
    }

    @Test
    fun bufferTrimsOldPrefixWithoutBreakingComposingSpan() {
        val b = RemoteImeTextBridge(maxBufferChars = 10)
        b.onCommitText("12345678")
        b.onSetComposingText("abcd")
        assertEquals(10, b.fullText().length)
        assertEquals("345678abcd", b.fullText())
        assertTrue(b.hasComposing())
        val ops = b.onCommitText("abXY")
        assertEquals(listOf(ImeRemoteOp.Backspace(2), ImeRemoteOp.Text("XY")), ops)
        assertEquals("345678abXY", b.fullText())
    }

    @Test
    fun continuousMultiWordGlideTypingTracksComposingAndSurroundingOffset() {
        val b = RemoteImeTextBridge()
        assertEquals(listOf(ImeRemoteOp.Text("hello")), b.onSetComposingText("hello"))
        assertEquals(0, b.composingStart())
        assertEquals(5, b.composingEnd())
        assertEquals(5, b.selectionStart())
        assertEquals(5, b.selectionEnd())

        b.onFinishComposingText()
        assertEquals(-1, b.composingStart())
        assertEquals(-1, b.composingEnd())
        assertEquals(listOf(ImeRemoteOp.Text(" ")), b.onCommitText(" "))
        assertEquals(listOf(ImeRemoteOp.Text("world")), b.onSetComposingText("world"))
        assertEquals("hello world", b.fullText())
        assertEquals(6, b.composingStart())
        assertEquals(11, b.composingEnd())

        val slice = b.getSurroundingSlice(5, 0)
        assertEquals("world", slice.text)
        assertEquals(6, slice.offset)
        assertEquals(5, slice.selectionStart)
        assertEquals(5, slice.selectionEnd)
    }

    @Test
    fun api34ReplaceTextHandlesCandidateSwapAppendAndUndo() {
        val b = RemoteImeTextBridge()
        b.onCommitText("hello ")
        // Replace "hello" before trailing space with "helps".
        val swapOps = b.onReplaceText(0, 5, "helps")
        assertEquals(listOf(ImeRemoteOp.Backspace(3), ImeRemoteOp.Text("ps ")), swapOps)
        assertEquals("helps ", b.fullText())
        assertEquals(6, b.selectionStart())
        assertEquals(6, b.selectionEnd())

        // Pure append via replaceText at caret.
        val appendOps = b.onReplaceText(6, 6, "world")
        assertEquals(listOf(ImeRemoteOp.Text("world")), appendOps)
        assertEquals("helps world", b.fullText())

        // Whole-word swipe undo via replaceText with empty replacement.
        val undoOps = b.onReplaceText(6, 11, "")
        assertEquals(listOf(ImeRemoteOp.Backspace(5)), undoOps)
        assertEquals("helps ", b.fullText())
    }

    @Test
    fun swipeBackspaceSelectionSupportsCommitEmptyAndDeleteSelection() {
        val b = RemoteImeTextBridge()
        b.onCommitText("one two three")
        b.onSetSelection(8, 13)
        assertTrue(b.hasSelection())
        assertEquals("three", b.getSelectedText())
        assertEquals("two ", b.getTextBeforeCursor(4))

        val slice = b.getSurroundingSlice(4, 0)
        assertEquals("two three", slice.text)
        assertEquals(4, slice.selectionStart)
        assertEquals(9, slice.selectionEnd)
        assertEquals(4, slice.offset)

        val delCommitOps = b.onCommitText("")
        assertEquals(listOf(ImeRemoteOp.Backspace(5)), delCommitOps)
        assertEquals("one two ", b.fullText())
        assertFalse(b.hasSelection())

        b.onSetSelection(4, 8)
        assertEquals("two ", b.getSelectedText())
        val delKeyOps = b.onDeleteSelection()
        assertEquals(listOf(ImeRemoteOp.Backspace(4)), delKeyOps)
        assertEquals("one ", b.fullText())
        assertFalse(b.hasSelection())
    }

    @Test
    fun nonTailComposingRegionBeforeTrailingSpaceReplacesWord() {
        val b = RemoteImeTextBridge()
        b.onCommitText("teh ")
        b.onSetComposingRegion(0, 3)
        assertTrue(b.hasComposing())
        val ops = b.onCommitText("the")
        assertEquals(listOf(ImeRemoteOp.Backspace(3), ImeRemoteOp.Text("he ")), ops)
        assertEquals("the ", b.fullText())
        assertFalse(b.hasComposing())
    }

    @Test
    fun externalCommittedSpaceKeepsAutoSpacingAccurate() {
        val b = RemoteImeTextBridge()
        b.onCommitText("hello")
        b.onExternalCommittedText(" ")
        assertEquals("hello ", b.fullText())
        assertEquals(" ", b.getTextBeforeCursor(1))
        assertEquals(6, b.cursorPosition())
    }

    @Test
    fun largeMultiWordSwipeDeleteExceedsOld32CharCap() {
        val b = RemoteImeTextBridge()
        val sentence = "a".repeat(50)
        b.onCommitText(sentence)
        val ops = b.onDeleteSurroundingText(50, 0)
        assertEquals(listOf(ImeRemoteOp.Backspace(50)), ops)
        assertEquals("", b.fullText())
    }
}
