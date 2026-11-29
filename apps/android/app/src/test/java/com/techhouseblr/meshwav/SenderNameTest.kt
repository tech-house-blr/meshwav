package com.techhouseblr.meshwav

import org.junit.Assert.assertEquals
import org.junit.Test

class SenderNameTest {
    @Test fun plainNameIsKept() = assertEquals("liberation", NoiseInitiator.cleanName("liberation".toByteArray()))

    @Test fun controlCharactersAndTheStoreSeparatorAreDropped() =
        assertEquals("ab c", NoiseInitiator.cleanName("a\u0000b\n |c".toByteArray()).replace("  ", " "))

    @Test fun longNamesAreCappedAt32Characters() = assertEquals(32, NoiseInitiator.cleanName("x".repeat(100).toByteArray()).length)

    @Test fun directionAndZeroWidthCharactersAreDropped() {
        assertEquals("Pixelfdp.exe", NoiseInitiator.cleanName("Pixel\u202Efdp.exe".toByteArray()))
        assertEquals("abcd", NoiseInitiator.cleanName("a\u200Bb\u2066c\uFEFFd".toByteArray()))
    }

    @Test fun sentNamesAreCutOnACharacterBoundary() {
        val sent = NoiseInitiator.nameBytes("\u00e9".repeat(20)) // 2 bytes each, 40 bytes in all
        assertEquals(32, sent.size)
        assertEquals("\u00e9".repeat(16), String(sent, Charsets.UTF_8))
        val odd = NoiseInitiator.nameBytes("a" + "\u00e9".repeat(20)) // 1 + 2n: the 32nd byte would split a character
        assertEquals("a" + "\u00e9".repeat(15), String(odd, Charsets.UTF_8))
        assertEquals("Pixel", String(NoiseInitiator.nameBytes("Pi\u202Exel"), Charsets.UTF_8).replace("\u202E", ""))
    }

    @Test fun emptyNameFallsBackToSenderNotTheAddress() {
        val p = PairingStore.Paired("100.64.0.9", 47900, ByteArray(32))
        assertEquals("Sender", p.label)
        assertEquals("pc", p.copy(name = "pc").label)
    }
}
