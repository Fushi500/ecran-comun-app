package app.ecrancomun

/**
 * Connection events and decoded frames arrive on separate threads, in either order.
 * The UI needs both before it can expose controls. A still desktop stays ready until
 * the connection, surface or decoder is lost.
 */
internal class ViewerPicture {
    private var connected = false
    private var displayed = false
    val ready: Boolean get() = connected && displayed

    // Native.nextVideo carries CLOCK_MONOTONIC receipt time through MediaCodec as PTS.
    // Resetting the cutoff also discards output still buffered or queued on the UI thread.
    @Volatile private var afterUs = Long.MIN_VALUE

    fun onConnected() {
        connected = true
    }

    fun reset(disconnected: Boolean, nowUs: Long = System.nanoTime() / 1_000) {
        if (disconnected) connected = false
        displayed = false
        afterUs = nowUs
    }

    fun onDisplayed(receivedUs: Long) {
        if (receivedUs > afterUs) displayed = true
    }

    /** One per video thread. Post once per fresh picture, never once per frame. */
    inner class Decoder {
        private var reportedUs = Long.MIN_VALUE
        val waiting: Boolean get() = reportedUs <= afterUs

        fun firstOutput(receivedUs: Long): Boolean {
            val cutoff = afterUs
            if (reportedUs > cutoff || receivedUs <= cutoff) return false
            reportedUs = receivedUs
            return true
        }
    }
}
