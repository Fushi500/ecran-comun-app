package app.ecrancomun

import kotlin.math.max
import kotlin.math.min

/**
 * How the host picture is scaled when the view resets: 1:1 pixels, fit (RustDesk's
 * Adaptive: whole picture, bars on two sides), fill (covers the screen, aspect kept, the
 * overflowing edges cropped and reachable by panning), or a custom percentage.
 */
enum class ScaleMode { ORIGINAL, ADAPTIVE, FILL, CUSTOM }

/**
 * Where the host picture sits in the view: its top-left corner at ([x], [y]) in view pixels
 * and [scale] view pixels per host pixel. Touch, cursor and picture all go through this
 * one transform. Plain numbers only, so it is unit tested. Modelled on RustDesk's mobile
 * canvas (`model.dart`: zoom limits 2024-2038, focal zoom 2737-2756, cursor centering
 * 2798-2858).
 */
class CanvasModel {
    var viewWidth = 0f
        private set
    var viewHeight = 0f
        private set
    var hostWidth = 1
        private set
    var hostHeight = 1
        private set

    var x = 0f
        private set
    var y = 0f
        private set
    var scale = 1f
        private set

    var scaleMode = ScaleMode.ADAPTIVE
    /** Custom scale, 5 to 1000 percent. */
    var customPercent = 100
        set(value) {
            field = value.coerceIn(5, 1000)
        }

    /** Canvas lock: blocks pinch and two-finger pan (checked by the gesture layer). */
    var locked = false

    fun setView(width: Float, height: Float) {
        viewWidth = width
        viewHeight = height
    }

    fun setHost(width: Int, height: Int) {
        hostWidth = width.coerceAtLeast(1)
        hostHeight = height.coerceAtLeast(1)
    }

    /** The scale that fits the whole picture in the view. */
    val fitScale: Float
        get() = if (viewWidth <= 0f || viewHeight <= 0f) 1f else min(viewWidth / hostWidth, viewHeight / hostHeight)

    /** The scale that covers the whole view, cropping the overflowing sides. */
    val fillScale: Float
        get() = if (viewWidth <= 0f || viewHeight <= 0f) 1f else max(viewWidth / hostWidth, viewHeight / hostHeight)

    /** Pinch limits: a third smaller than fit, and at least 1.5 or the scale that fills. */
    val minScale: Float get() = fitScale / 1.5f
    val maxScale: Float
        get() = if (viewWidth <= 0f || viewHeight <= 0f) 1.5f else max(1.5f, fillScale)

    fun modeScale(): Float = when (scaleMode) {
        ScaleMode.ORIGINAL -> 1f
        ScaleMode.ADAPTIVE -> fitScale
        ScaleMode.FILL -> fillScale
        ScaleMode.CUSTOM -> customPercent / 100f
    }

    /** Back to the scale mode's scale, centered. */
    fun reset() {
        scale = modeScale()
        center()
    }

    fun center() {
        x = (viewWidth - hostWidth * scale) / 2
        y = (viewHeight - hostHeight * scale) / 2
    }

    /**
     * Multiply the scale by [ratio] (clamped) keeping the host point under ([fx], [fy]) fixed.
     * The clamps widen to include the scale mode's own scale, so a Custom scale outside the
     * pinch range does not snap back on the next two-finger move.
     */
    fun zoomBy(ratio: Float, fx: Float, fy: Float) {
        val old = scale
        val mode = modeScale()
        val low = min(minScale, mode)
        val high = max(max(minScale, maxScale), mode)
        scale = (scale * ratio).coerceIn(low, high)
        x = fx - (fx - x) / old * scale
        y = fy - (fy - y) / old * scale
    }

    fun panBy(dx: Float, dy: Float) {
        x += dx
        y += dy
    }

    /** Restore a saved placement (after the soft keyboard closes). */
    fun restore(x: Float, y: Float, scale: Float) {
        this.x = x
        this.y = y
        this.scale = scale
    }

    fun hostX(viewX: Float): Float = (viewX - x) / scale
    fun hostY(viewY: Float): Float = (viewY - y) / scale
    fun viewX(hostX: Float): Float = x + hostX * scale
    fun viewY(hostY: Float): Float = y + hostY * scale

    /** True when the view point lies on the picture. */
    fun inPicture(viewX: Float, viewY: Float): Boolean {
        val hx = hostX(viewX)
        val hy = hostY(viewY)
        return hx >= 0f && hy >= 0f && hx < hostWidth && hy < hostHeight
    }

    /** The visible part of the view in host pixels (it can reach past the picture). */
    val visibleLeft: Float get() = hostX(0f)
    val visibleTop: Float get() = hostY(0f)
    val visibleRight: Float get() = hostX(viewWidth)
    val visibleBottom: Float get() = hostY(viewHeight)

    fun clampHostX(hx: Float): Float = hx.coerceIn(0f, (hostWidth - 1).toFloat())
    fun clampHostY(hy: Float): Float = hy.coerceIn(0f, (hostHeight - 1).toFloat())

    /**
     * Center the picture, then, on each axis where it is larger than the view, move it so
     * the host point ([hx], [hy]) is in the middle without showing past an edge.
     */
    fun centerOn(hx: Float, hy: Float) {
        center()
        val minX = viewWidth - hostWidth * scale
        if (minX < 0f) x = (viewWidth / 2 - hx * scale).coerceIn(minX, 0f)
        val minY = viewHeight - hostHeight * scale
        if (minY < 0f) y = (viewHeight / 2 - hy * scale).coerceIn(minY, 0f)
    }
}
