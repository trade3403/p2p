package com.p2p.remote

import android.media.MediaCodec
import android.media.MediaFormat
import android.media.MediaCodecList
import android.media.MediaCodecInfo
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.view.Surface

/**
 * Bounded Annex-B H.264 access-unit decoder rendered to a TextureView Surface.
 * MediaCodec (hardware when the device provides an AVC HW decoder) runs off UI.
 * A new encoder GOP carries SPS/PPS after reconnect or a mode switch.
 */
internal class H264SurfaceDecoder(
    private val onRendered: (Long) -> Unit,
    private val onDecoderError: (Long, String) -> Unit,
) {
    companion object {
        private fun emulator():Boolean =
            Build.HARDWARE.contains("goldfish",true) ||
            Build.HARDWARE.contains("ranchu",true) ||
            Build.FINGERPRINT.startsWith("generic") ||
            Build.FINGERPRINT.contains("sdk_gphone",true)

        private fun capableHardware(info:MediaCodecInfo,w:Int,h:Int):Boolean {
            if(Build.VERSION.SDK_INT<29 || emulator()) return false
            if(info.isEncoder || !info.isHardwareAccelerated || info.isSoftwareOnly ||
                info.name.contains("goldfish",true) || info.name.contains("ranchu",true)) return false
            return runCatching {
                info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC)
                    .videoCapabilities.areSizeAndRateSupported(w,h,30.0)
            }.getOrDefault(false)
        }

        fun supportsFullHd30():Boolean = runCatching {
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any {
                capableHardware(it,1920,1080)
            }
        }.getOrDefault(false)
    }
    private val thread = HandlerThread("P2PRemote-H264").apply { start() }
    private val handler = Handler(thread.looper)
    private val admissions = AvcDecodeQueue()
    fun isCurrent(g: Long): Boolean = admissions.isCurrent(g)

    // Worker-local candidate identity; never read these separately from UI.
    private var codecName = ""
    private var hardware: Boolean? = null
    fun outputState(): AvcDecodeQueue.OutputState = admissions.outputState()
    val droppedFrames:Long get()=admissions.droppedFrames
    // Worker-owned, never cleared by an older task on behalf of a later loss.
    private var needsIdr = true
    private var workerTicket: AvcDecodeQueue.Ticket? = null
    private var surface: Surface? = null
    private var codec: MediaCodec? = null
    private var width = 0
    private var height = 0
    private var lastErrorAt = 0L
    private val outputPoll = AvcOutputPoll()
    private var pendingPoll: Runnable? = null
    private val outputInfo = MediaCodec.BufferInfo()

    // Serialize submission and lifecycle posting, including callers from
    // different threads. MediaCodec operations remain on the worker.
    @Synchronized fun attachSurface(newSurface: Surface?) {
        if (!admissions.invalidate()) {
            newSurface?.release()
            return
        }
        handler.post {
            closeCodec()
            workerTicket = null
            lastErrorAt = 0L
            surface?.release()
            surface = newSurface
        }
    }

    @Synchronized fun offer(packet: ByteArray, requireFullHdHardware:Boolean=false) {
        val header = AvcPayload.parse(packet) ?: return
        val ticket = admissions.admit(header.width, header.height) ?: return
        val g = ticket.generation
        val accepted = handler.post {
            try {
                if (isCurrent(g)) {
                    // The first admitted unit after a producer-side loss
                    // must not inherit a decoder with missing references.
                    if (workerTicket != ticket) {
                        admissions.beginRecovery(g)
                        closeCodec()
                        if (workerTicket?.generation != g) lastErrorAt = 0L
                        workerTicket = ticket
                    }
                    decode(header, g, requireFullHdHardware)
                }
            } catch (error: Exception) {
                handleDecoderError(g, error)
            } finally {
                admissions.complete(ticket)
            }
        }
        if (!accepted) admissions.complete(ticket)
    }

    private fun decode(unit: AvcPayload, g: Long, requireFullHdHardware:Boolean) {
        val target = surface ?: return
        if (!target.isValid) return
        val w = unit.width
        val h = unit.height
        val packet = unit.bytes
        // Only scan for a random-access unit when recovery is necessary.
        // A fresh decoder cannot use parameter sets from the retired codec.
        if (needsIdr || codec == null || width != w || height != h) {
            if (!unit.hasSelfContainedIdr()) return
            closeCodec()
            val format=MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC,w,h)
            if(Build.VERSION.SDK_INT>=30) format.setInteger(MediaFormat.KEY_LOW_LATENCY,1)
            val candidates=MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
                .filter { !it.isEncoder && it.supportedTypes.any { t -> t.equals(MediaFormat.MIMETYPE_VIDEO_AVC,true) } }
                .filter { !requireFullHdHardware || (w<=1280 && h<=720) || capableHardware(it,w,h) }
                .sortedByDescending { if(Build.VERSION.SDK_INT>=29 && it.isHardwareAccelerated) 1 else 0 }
            for(info in candidates) {
                var candidate:MediaCodec?=null
                try {
                    candidate=MediaCodec.createByCodecName(info.name)
                    candidate.configure(format,target,null,0)
                    candidate.start()
                    codec=candidate
                    codecName=info.name
                    // Emulator virtual codecs may advertise hardware acceleration even
                    // when no physical hardware decoder is used by the guest.
                    val virtualCodec = info.name.contains("goldfish", ignoreCase = true) ||
                        info.name.contains("ranchu", ignoreCase = true)
                    val emulator = Build.HARDWARE.contains("goldfish", ignoreCase = true) ||
                        Build.HARDWARE.contains("ranchu", ignoreCase = true) ||
                        Build.FINGERPRINT.startsWith("generic") ||
                        Build.FINGERPRINT.contains("sdk_gphone", ignoreCase = true)
                    hardware = when {
                        virtualCodec -> false
                        emulator -> if (Build.VERSION.SDK_INT >= 29 && info.isSoftwareOnly) false else null
                        Build.VERSION.SDK_INT >= 29 -> info.isHardwareAccelerated
                        else -> null
                    }
                    width=w
                    height=h
                    needsIdr = false
                    break
                } catch (_:Exception) { try { candidate?.release() } catch (_:Exception) {} }
            }
            check(codec!=null) {"No usable AVC decoder"}
        }
        val decoder = codec ?: return
        val accessUnitSize = packet.size - 4
        val inputId = decoder.dequeueInputBuffer(5000L)
        if (inputId < 0) {
            admissions.recordWorkerDrop(g)
            closeCodec()
            return
        }
        val input = decoder.getInputBuffer(inputId)
        if (input == null || input.capacity() < accessUnitSize) {
            decoder.queueInputBuffer(inputId, 0, 0, 0, 0)
            admissions.recordWorkerDrop(g)
            closeCodec()
            return
        }
        input.clear()
        input.put(packet, 4, accessUnitSize)
        val ptsUs = SystemClock.elapsedRealtimeNanos() / 1000L
        decoder.queueInputBuffer(inputId, 0, accessUnitSize, ptsUs, 0)
        outputPoll.onInput(SystemClock.elapsedRealtime())
        drainOutput(decoder, g)
        scheduleOutputPoll(decoder, g)
    }

    private fun scheduleOutputPoll(decoder: MediaCodec, g: Long) {
        if (pendingPoll != null || codec !== decoder || !isCurrent(g)) return
        val delay = outputPoll.nextDelay(SystemClock.elapsedRealtime()) ?: return
        val task = Runnable {
            pendingPoll = null
            if (codec === decoder && isCurrent(g)) {
                try {
                    drainOutput(decoder, g)
                    scheduleOutputPoll(decoder, g)
                } catch (error: Exception) {
                    handleDecoderError(g, error)
                }
            }
        }
        pendingPoll = task
        if (!handler.postDelayed(task, delay)) pendingPoll = null
    }

    private fun handleDecoderError(g: Long, error: Exception) {
        admissions.beginRecovery(g)
        closeCodec()
        val now = SystemClock.elapsedRealtime()
        if (isCurrent(g) && now - lastErrorAt > 5000) {
            lastErrorAt = now
            onDecoderError(g, "H.264 解码失败：${error.javaClass.simpleName}")
        }
    }

    // Read the actual per-buffer output format, not the requested AVC header.
    // Cropping excludes codec alignment padding. Missing/invalid format stays unknown.
    private fun outputDimensions(decoder: MediaCodec, outputId: Int): Pair<Int, Int>? =
        runCatching {
            val format = decoder.getOutputFormat(outputId)
            val w = format.getInteger(MediaFormat.KEY_WIDTH)
            val h = format.getInteger(MediaFormat.KEY_HEIGHT)
            val keys = listOf("crop-left", "crop-top", "crop-right", "crop-bottom")
            val present = keys.count { format.containsKey(it) }
            if (w <= 0 || h <= 0 || (present != 0 && present != 4)) null
            else if (present == 0) w to h
            else {
                val left = format.getInteger(keys[0])
                val top = format.getInteger(keys[1])
                val right = format.getInteger(keys[2])
                val bottom = format.getInteger(keys[3])
                if (left < 0 || top < 0 || right < left || bottom < top ||
                    right >= w || bottom >= h) null
                else (right-left+1) to (bottom-top+1)
            }
        }.getOrNull()

    private fun drainOutput(decoder: MediaCodec, g: Long) {
        val info = outputInfo
        repeat(6) {
            when (val outputId = decoder.dequeueOutputBuffer(info, 0L)) {
                MediaCodec.INFO_TRY_AGAIN_LATER -> return
                MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> Unit
                else -> {
                    if (outputId >= 0) {
                        // A reset cannot occur between the generation check
                        // and submission of this output buffer to the Surface.
                        val dimensions = if (info.size > 0) outputDimensions(decoder, outputId) else null
                        val rendered = info.size > 0 && admissions.submitOutput(
                            g, AvcDecodeQueue.DecoderIdentity(codecName, hardware,
                                dimensions?.first, dimensions?.second)) {
                            decoder.releaseOutputBuffer(outputId, true)
                        }
                        if (!rendered) decoder.releaseOutputBuffer(outputId, false)
                        if (rendered && isCurrent(g)) onRendered(g)
                    }
                }
            }
        }
    }

    private fun closeCodec() {
        pendingPoll?.let { handler.removeCallbacks(it) }
        pendingPoll = null
        outputPoll.reset()
        needsIdr = true
        codecName=""
        hardware=null
        val decoder = codec ?: return
        codec = null
        width = 0
        height = 0
        try { decoder.stop() } catch (_: Exception) {}
        try { decoder.release() } catch (_: Exception) {}
    }

    @Synchronized fun reset() {
        if (admissions.invalidate()) {
            handler.post {
                closeCodec()
                workerTicket = null
                lastErrorAt = 0L
            }
        }
    }

    @Synchronized fun close() {
        if (!admissions.close()) return
        handler.post {
            closeCodec()
            workerTicket = null
            surface?.release()
            surface = null
            thread.quitSafely()
        }
    }
}
