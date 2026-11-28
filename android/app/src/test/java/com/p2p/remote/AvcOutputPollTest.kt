package com.p2p.remote

import org.junit.Assert.*
import org.junit.Test

class AvcOutputPollTest {
    @Test fun boundedTailAndReset() {
        val poll = AvcOutputPoll()
        assertNull(poll.nextDelay(100))
        poll.onInput(100)
        assertEquals(2L, poll.nextDelay(100)!!)
        assertEquals(8L, poll.nextDelay(116)!!)
        assertEquals(1L, poll.nextDelay(179)!!)
        assertNull(poll.nextDelay(180))
        poll.onInput(175)
        assertEquals(2L, poll.nextDelay(180)!!)
        poll.reset()
        assertNull(poll.nextDelay(181))
    }
    @Test fun rejectsBackwardClock() {
        val poll = AvcOutputPoll()
        poll.onInput(100)
        assertNull(poll.nextDelay(99))
    }
}
