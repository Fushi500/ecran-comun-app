package app.ecrancomun

/**
 * One local still, owned by the foreground viewer. All state changes run on the
 * UI thread. Block input as soon as the copy starts and discard late callbacks
 * after Resume, surface loss, or a switch to another computer.
 */
internal class PictureFreeze<Frame : Any>(
    private val releaseInput: () -> Unit,
    private val changed: () -> Unit,
    private val failed: () -> Unit,
) {
    // The background worker can check that a queued copy is still wanted.
    @Volatile private var pending: Any? = null
    var frame: Frame? = null
        private set
    val active: Boolean get() = pending != null || frame != null

    fun freeze(copy: (current: () -> Boolean, complete: (Frame?) -> Unit) -> Unit) {
        if (active) return
        // Button and key releases must reach the host before the input gate closes.
        releaseInput()
        val request = Any()
        pending = request
        changed()
        copy({ pending === request }) { result ->
            if (pending === request) {
                pending = null
                frame = result
                changed()
                if (result == null) failed()
            }
        }
    }

    fun clear() {
        if (!active) return
        pending = null
        frame = null
        changed()
    }
}
