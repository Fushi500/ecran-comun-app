package app.ecrancomun

import kotlin.math.roundToInt

/** Where a host picture of [contentWidth] x [contentHeight] sits inside a view, aspect kept. */
data class Letterbox(val left: Int, val top: Int, val width: Int, val height: Int) {
    companion object {
        fun fit(viewWidth: Int, viewHeight: Int, contentWidth: Int, contentHeight: Int): Letterbox {
            if (viewWidth <= 0 || viewHeight <= 0 || contentWidth <= 0 || contentHeight <= 0) {
                return Letterbox(0, 0, viewWidth.coerceAtLeast(0), viewHeight.coerceAtLeast(0))
            }
            val scale = minOf(
                viewWidth.toDouble() / contentWidth,
                viewHeight.toDouble() / contentHeight,
            )
            val width = (contentWidth * scale).roundToInt().coerceIn(1, viewWidth)
            val height = (contentHeight * scale).roundToInt().coerceIn(1, viewHeight)
            return Letterbox((viewWidth - width) / 2, (viewHeight - height) / 2, width, height)
        }
    }
}
