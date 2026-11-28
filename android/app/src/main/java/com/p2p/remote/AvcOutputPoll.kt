package com.p2p.remote

/** Worker-local bounded tail polling after actual queued input. No idle spin. */
internal class AvcOutputPoll {
    private var lastInputAt: Long? = null
    fun onInput(now: Long) { lastInputAt = now }
    fun reset() { lastInputAt = null }
    fun nextDelay(now: Long): Long? {
        val start = lastInputAt ?: return null
        val elapsed = now - start
        if (elapsed < 0 || elapsed >= 80L) return null
        return minOf(if (elapsed < 16L) 2L else 8L, 80L - elapsed)
    }
}
