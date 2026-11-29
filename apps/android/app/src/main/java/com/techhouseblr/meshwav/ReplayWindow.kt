package com.techhouseblr.meshwav

/**
 * Sliding replay window (1024 packets) over u32 sequence numbers, the same as the Rust `ReplayWindow`.
 * Call [accept] only with the sequence number of a packet that already passed authentication.
 * Not thread safe: the receive thread owns it.
 */
class ReplayWindow {
    private var highest = 0L
    private var seenAny = false
    private val bits = LongArray(WORDS)

    private fun get(off: Int) = (bits[off / 64] ushr (off % 64)) and 1L == 1L
    private fun set(off: Int) { bits[off / 64] = bits[off / 64] or (1L shl (off % 64)) }

    /** Records [seq] (0..2^32-1). Returns false when it is a repeat or too old. */
    fun accept(seq: Long): Boolean {
        if (!seenAny) {
            seenAny = true; highest = seq; bits.fill(0); set(0)
            return true
        }
        if (seq > highest) {
            val shift = seq - highest
            if (shift >= WINDOW) bits.fill(0) else {
                val ws = (shift / 64).toInt()
                val bs = (shift % 64).toInt()
                for (i in WORDS - 1 downTo 0) {
                    var v = if (i >= ws) bits[i - ws] shl bs else 0L
                    if (bs > 0 && i > ws) v = v or (bits[i - ws - 1] ushr (64 - bs))
                    bits[i] = v
                }
            }
            highest = seq
            set(0)
            return true
        }
        val off = highest - seq
        if (off >= WINDOW || get(off.toInt())) return false
        set(off.toInt())
        return true
    }

    companion object {
        const val WORDS = 16
        const val WINDOW = WORDS * 64
    }
}
