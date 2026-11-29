package com.techhouseblr.meshwav

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ReplayWindowTest {
    @Test fun repeatsAreRejected() {
        val w = ReplayWindow()
        assertTrue(w.accept(5)); assertFalse(w.accept(5))
        assertTrue(w.accept(6)); assertFalse(w.accept(6)); assertFalse(w.accept(5))
    }

    @Test fun reorderedPacketsInsideTheWindowAreAcceptedOnce() {
        val w = ReplayWindow()
        assertTrue(w.accept(100)); assertTrue(w.accept(103))
        assertTrue(w.accept(101)); assertFalse(w.accept(101))
        assertTrue(w.accept(102)); assertFalse(w.accept(103))
    }

    @Test fun tooOldPacketsAreRejected() {
        val w = ReplayWindow()
        assertTrue(w.accept(5000))
        assertFalse(w.accept(5000L - ReplayWindow.WINDOW))
        assertTrue(w.accept(5000L - ReplayWindow.WINDOW + 1))
        assertFalse(w.accept(1))
    }

    @Test fun historySurvivesShiftsAcrossWordBoundaries() {
        val w = ReplayWindow()
        for (s in 0L..299L) assertTrue(w.accept(s))
        for (s in 0L..299L) assertFalse("seq $s", w.accept(s))
        assertTrue(w.accept(300 + 64)); assertTrue(w.accept(300 + 64 + 63))
        for (s in 0L..299L) assertFalse("seq $s", w.accept(s))
        assertFalse(w.accept(364)); assertFalse(w.accept(427)); assertTrue(w.accept(400))
    }

    @Test fun aBigJumpClearsTheWindow() {
        val w = ReplayWindow()
        for (s in 0L..9L) w.accept(s)
        assertTrue(w.accept(10_000)); assertFalse(w.accept(10_000))
        assertTrue(w.accept(9_999))
    }

    @Test fun highSequenceNumbersWork() {
        val w = ReplayWindow()
        assertTrue(w.accept(0xFFFF_FFF0L)); assertTrue(w.accept(0xFFFF_FFFFL))
        assertFalse(w.accept(0xFFFF_FFF0L)); assertTrue(w.accept(0xFFFF_FFF1L))
    }
}
