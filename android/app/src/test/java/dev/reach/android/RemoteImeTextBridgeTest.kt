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
}
