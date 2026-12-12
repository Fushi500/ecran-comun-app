package app.ecrancomun

import kotlin.math.hypot

/** Mouse output of [TouchMapper], in the host display's pixel space. */
interface MouseSink {
    fun move(x: Int, y: Int)

    /** 1 left, 2 middle, 3 right. */
    fun button(button: Int, pressed: Boolean)

    /** 120 per wheel notch; positive is up (vertical) or right (horizontal). */
    fun scroll(amount: Int, horizontal: Boolean)
}

/**
 * Gesture thresholds, from Flutter's gesture constants that RustDesk's recognizers use
 * (`kTouchSlop` 18, `kPanSlop` 36, `kScaleSlop` 18, `kDoubleTapSlop` 100 logical pixels,
 * `kLongPressTimeout` 500 ms, `kDoubleTapTimeout` 300 ms, `kDoubleTapMinTime` 40 ms) and
 * the three-finger wheel of `remote_input.dart` (one notch per 4 logical pixels).
 */
class GestureConfig(density: Float) {
    val touchSlop = 18f * density
    val panSlop = 36f * density
    val scaleSlop = 18f * density
    val doubleTapSlop = 100f * density
    val scrollPxPerStep = 4f * density
    val longPressMs = 500L
    val doubleTapMs = 300L
    val doubleTapMinMs = 40L
}

/**
 * Touch gestures to mouse input and canvas moves, as RustDesk's mobile remote page does
 * (`remote_input.dart`, `gestures.dart`). No Android types: the caller feeds pointer
 * positions in view pixels with event times, and calls [tick] when [nextDeadline] passes
 * (a single tap waits for the double-tap window; a long press fires on time).
 *
 * Touch mode, the finger is the pointer:
 * - down moves the cursor there; tap = left click (after the double-tap window);
 * - double tap = two left clicks at the first tap's point;
 * - long press = right click at the point;
 * - one-finger drag = left-button drag from the touch point;
 * - two-finger tap does nothing.
 *
 * Mouse mode, the screen is a trackpad:
 * - tap = left click at the cursor; double tap = two clicks;
 * - one-finger drag moves the cursor relatively (the canvas follows when zoomed);
 * - double tap and move = left-button drag;
 * - long press = right click; two-finger tap = right click.
 *
 * Both: two fingers pan and pinch the canvas (unless locked), three fingers moving
 * vertically turn the wheel.
 */
class TouchMapper(
    private val sink: MouseSink,
    val canvas: CanvasModel,
    private val config: GestureConfig,
    private val onCanvasChanged: () -> Unit = {},
) {
    private enum class State {
        IDLE,
        /** One finger down, nothing decided. */
        PENDING,
        /** A second tap's finger is down within the double-tap window. */
        SECOND_DOWN,
        /** The long press fired; the rest of this touch does nothing. */
        LONG_DONE,
        /** Touch mode: left button held, cursor follows the finger. */
        TOUCH_DRAG,
        /** Mouse mode: the finger moves the cursor relatively. */
        MOUSE_PAN,
        /** Mouse mode: double tap and move, left button held. */
        HOLD_DRAG,
        /** Two or more fingers, nothing decided. */
        MULTI_PENDING,
        MULTI_SCALE,
        THREE_SCROLL,
        /** The rest of this touch is ignored. */
        IGNORE,
    }

    var mouseMode = false

    /** The tracked cursor in host pixels (the last position sent). */
    var cursorX = 0f
        private set
    var cursorY = 0f
        private set

    private var state = State.IDLE
    private var pointers = 0
    private var maxPointers = 0

    private var downX = 0f
    private var downY = 0f
    private var downTime = 0L
    private var lastX = 0f
    private var lastY = 0f
    private var moved = false

    private var longPressAt: Long? = null

    /** A tap waiting for the double-tap window to pass. */
    private var tapAt: Long? = null
    private var tapX = 0f
    private var tapY = 0f
    private var tapDownTime = 0L

    private var startCx = 0f
    private var startCy = 0f
    private var startSpan = 0f
    private var lastCx = 0f
    private var lastCy = 0f
    private var lastSpan = 0f
    private var multiTapPossible = false
    private var scrollIntegral = 0f

    /** Put the cursor somewhere without a gesture (the host center at start). */
    fun setCursor(hx: Float, hy: Float) {
        cursorX = canvas.clampHostX(hx)
        cursorY = canvas.clampHostY(hy)
    }

    /** The earliest time [tick] has work to do, or null. */
    fun nextDeadline(): Long? = listOfNotNull(tapAt, longPressAt).minOrNull()

    fun tick(now: Long) {
        val tap = tapAt
        if (tap != null && now >= tap) {
            tapAt = null
            fireTap()
        }
        val long = longPressAt
        if (long != null && now >= long && state == State.PENDING) {
            longPressAt = null
            state = State.LONG_DONE
            if (mouseMode) {
                click(3)
            } else if (canvas.inPicture(downX, downY)) {
                moveToView(downX, downY)
                click(3)
            }
        }
    }

    private fun fireTap() {
        if (mouseMode) {
            click(1)
        } else if (canvas.inPicture(tapX, tapY)) {
            click(1)
        }
    }

    private fun click(button: Int) {
        sink.button(button, true)
        sink.button(button, false)
    }

    private fun sendCursor() {
        sink.move(cursorX.toInt(), cursorY.toInt())
    }

    /** Touch mode: the cursor to a view point, clamped to the picture. */
    private fun moveToView(vx: Float, vy: Float) {
        cursorX = canvas.clampHostX(canvas.hostX(vx))
        cursorY = canvas.clampHostY(canvas.hostY(vy))
        sendCursor()
    }

    /** First finger down. */
    fun onDown(x: Float, y: Float, timeMs: Long) {
        pointers = 1
        maxPointers = 1
        moved = false
        lastX = x
        lastY = y
        val pending = tapAt
        if (pending != null &&
            timeMs <= pending &&
            timeMs - tapDownTime >= config.doubleTapMinMs &&
            hypot(x - tapX, y - tapY) <= config.doubleTapSlop
        ) {
            // A second tap inside the double-tap window.
            tapAt = null
            state = State.SECOND_DOWN
            downX = x
            downY = y
            downTime = timeMs
            longPressAt = null
            return
        }
        if (pending != null) {
            // Too far for a double tap: the first tap stands alone.
            tapAt = null
            fireTap()
        }
        state = State.PENDING
        downX = x
        downY = y
        downTime = timeMs
        longPressAt = timeMs + config.longPressMs
        if (!mouseMode && canvas.inPicture(x, y)) moveToView(x, y)
    }

    /** Another finger down; ([cx], [cy]) and [span] describe all fingers now down. */
    fun onPointerDown(pointerCount: Int, cx: Float, cy: Float, span: Float) {
        pointers = pointerCount
        maxPointers = maxOf(maxPointers, pointerCount)
        longPressAt = null
        when (state) {
            State.PENDING, State.SECOND_DOWN -> {
                // A tap waiting for its double-tap window (or the first of a double tap
                // that did not happen) stands alone.
                if (state == State.SECOND_DOWN) fireTap() else flushTap()
                state = State.MULTI_PENDING
                multiTapPossible = !moved
            }
            State.TOUCH_DRAG, State.HOLD_DRAG -> {
                sink.button(1, false)
                state = State.MULTI_PENDING
                multiTapPossible = false
            }
            State.MOUSE_PAN, State.LONG_DONE -> {
                state = State.MULTI_PENDING
                multiTapPossible = false
            }
            State.MULTI_SCALE -> if (pointerCount >= 3) {
                state = State.THREE_SCROLL
                scrollIntegral = 0f
            }
            else -> {}
        }
        startCx = cx
        startCy = cy
        startSpan = span
        lastCx = cx
        lastCy = cy
        lastSpan = span
    }

    /** A finger lifted while [remaining] others stay. */
    fun onPointerUp(remaining: Int, cx: Float, cy: Float, span: Float) {
        pointers = remaining
        startCx = cx
        startCy = cy
        startSpan = span
        lastCx = cx
        lastCy = cy
        lastSpan = span
    }

    /**
     * Movement: ([x], [y]) is the first finger, ([cx], [cy]) the centroid and [span] the
     * mean distance of the fingers from it.
     */
    fun onMove(x: Float, y: Float, cx: Float, cy: Float, span: Float, timeMs: Long) {
        val dx = x - lastX
        val dy = y - lastY
        lastX = x
        lastY = y
        when (state) {
            State.PENDING -> {
                val distance = hypot(x - downX, y - downY)
                if (distance > config.touchSlop) {
                    moved = true
                    longPressAt = null
                }
                if (distance > config.panSlop) startOneFingerPan(x, y)
            }
            State.SECOND_DOWN -> if (hypot(x - downX, y - downY) > config.touchSlop) {
                if (mouseMode) {
                    state = State.HOLD_DRAG
                    sink.button(1, true)
                    mousePan(dx, dy)
                } else {
                    // Not a double tap: the first tap stands, and this touch starts over.
                    fireTap()
                    state = State.PENDING
                    moved = true
                    if (canvas.inPicture(downX, downY)) moveToView(downX, downY)
                    if (hypot(x - downX, y - downY) > config.panSlop) startOneFingerPan(x, y)
                }
            }
            State.TOUCH_DRAG -> moveToView(x, y)
            State.MOUSE_PAN, State.HOLD_DRAG -> mousePan(dx, dy)
            State.MULTI_PENDING -> {
                if (pointers < 2) return
                if (hypot(cx - startCx, cy - startCy) > config.touchSlop ||
                    kotlin.math.abs(span - startSpan) > config.touchSlop
                ) {
                    multiTapPossible = false
                }
                val accepted = hypot(cx - startCx, cy - startCy) > config.panSlop ||
                    kotlin.math.abs(span - startSpan) > config.scaleSlop
                if (accepted) {
                    state = if (pointers >= 3) State.THREE_SCROLL else State.MULTI_SCALE
                    scrollIntegral = 0f
                    lastCx = cx
                    lastCy = cy
                    lastSpan = span
                }
            }
            State.MULTI_SCALE -> {
                if (pointers == 2 && !canvas.locked) {
                    if (lastSpan > 0f && span > 0f) canvas.zoomBy(span / lastSpan, cx, cy)
                    canvas.panBy(cx - lastCx, cy - lastCy)
                    onCanvasChanged()
                }
                lastCx = cx
                lastCy = cy
                lastSpan = span
            }
            State.THREE_SCROLL -> {
                if (pointers == 3) {
                    // remote_input.dart 520-531: a notch once past 4 logical pixels, then restart.
                    scrollIntegral += (cy - lastCy) / config.scrollPxPerStep
                    if (scrollIntegral > 1f) {
                        sink.scroll(120, false)
                        scrollIntegral = 0f
                    } else if (scrollIntegral < -1f) {
                        sink.scroll(-120, false)
                        scrollIntegral = 0f
                    }
                }
                lastCx = cx
                lastCy = cy
                lastSpan = span
            }
            State.IDLE, State.LONG_DONE, State.IGNORE -> {}
        }
    }

    private fun startOneFingerPan(x: Float, y: Float) {
        if (mouseMode) {
            state = State.MOUSE_PAN
            // Recenter when the cursor is off the visible part (remote_input.dart 395-404).
            if (cursorX < canvas.visibleLeft - 1 || cursorX > canvas.visibleRight + 1 ||
                cursorY < canvas.visibleTop - 1 || cursorY > canvas.visibleBottom + 1
            ) {
                setCursor(canvas.hostX(canvas.viewWidth / 2), canvas.hostY(canvas.viewHeight / 2))
                sendCursor()
            }
            return
        }
        if (!canvas.inPicture(downX, downY)) {
            state = State.IGNORE
            return
        }
        state = State.TOUCH_DRAG
        // The drag starts where the finger went down (remote_input.dart 384-393).
        moveToView(downX, downY)
        sink.button(1, true)
        moveToView(x, y)
    }

    /**
     * Mouse mode: move the cursor by a view-pixel delta. When zoomed in, the canvas pans
     * once the cursor passes the middle of the visible part, so the cursor stays in view
     * (RustDesk `CursorModel.updatePan`, `model.dart` 3362-3480).
     */
    private fun mousePan(viewDx: Float, viewDy: Float) {
        val s = canvas.scale
        var dx = viewDx / s
        var dy = viewDy / s
        val left = canvas.visibleLeft
        val right = canvas.visibleRight
        val top = canvas.visibleTop
        val bottom = canvas.visibleBottom
        val midX = (left + right) / 2
        val midY = (top + bottom) / 2
        var panX = false
        if (dx > 0) {
            val canvasCanMove = canvas.hostWidth - right
            panX = cursorX + dx > midX && canvasCanMove > 0
            dx = if (panX) minOf(dx, canvasCanMove) else minOf(dx, right - cursorX)
        } else if (dx < 0) {
            val canvasCanMove = -left
            panX = cursorX + dx < midX && canvasCanMove < 0
            dx = if (panX) maxOf(dx, canvasCanMove) else maxOf(dx, left - cursorX)
        }
        var panY = false
        if (dy > 0) {
            val canvasCanMove = canvas.hostHeight - bottom
            panY = cursorY + dy > midY && canvasCanMove > 0
            dy = if (panY) minOf(dy, canvasCanMove) else minOf(dy, bottom - cursorY)
        } else if (dy < 0) {
            val canvasCanMove = -top
            panY = cursorY + dy < midY && canvasCanMove < 0
            dy = if (panY) maxOf(dy, canvasCanMove) else maxOf(dy, top - cursorY)
        }
        if (dx == 0f && dy == 0f) return
        val nx = canvas.clampHostX(cursorX + dx)
        val ny = canvas.clampHostY(cursorY + dy)
        val movedX = nx - cursorX
        val movedY = ny - cursorY
        cursorX = nx
        cursorY = ny
        if ((panX && movedX != 0f) || (panY && movedY != 0f)) {
            canvas.panBy(if (panX) -movedX * s else 0f, if (panY) -movedY * s else 0f)
            onCanvasChanged()
        }
        sendCursor()
    }

    /** Last finger up at ([x], [y]). */
    fun onUp(x: Float, y: Float, timeMs: Long) {
        longPressAt = null
        when (state) {
            State.PENDING -> if (!moved) {
                tapX = downX
                tapY = downY
                tapDownTime = downTime
                tapAt = timeMs + config.doubleTapMs
            }
            State.SECOND_DOWN -> {
                // Double tap: two clicks at the first tap's point (touch) or the cursor.
                if (mouseMode || canvas.inPicture(tapX, tapY)) {
                    click(1)
                    click(1)
                }
            }
            State.TOUCH_DRAG -> {
                moveToView(x, y)
                sink.button(1, false)
            }
            State.HOLD_DRAG -> sink.button(1, false)
            State.MULTI_PENDING -> if (mouseMode && maxPointers == 2 && multiTapPossible &&
                timeMs - downTime <= config.doubleTapMs
            ) {
                click(3)
            }
            else -> {}
        }
        state = State.IDLE
        pointers = 0
    }

    /** The system took the gesture away: release a held button, send no click. */
    fun onCancel() {
        if (state == State.TOUCH_DRAG || state == State.HOLD_DRAG) sink.button(1, false)
        state = State.IDLE
        pointers = 0
        longPressAt = null
        tapAt = null
    }

    /** A pending single tap fires now (a new gesture overrides the double-tap wait). */
    private fun flushTap() {
        if (tapAt != null) {
            tapAt = null
            fireTap()
        }
    }
}

/**
 * The viewer's mouse output: applies the local swap-buttons and reverse-wheel settings and
 * remembers which host button each press went to, so the release always matches the press
 * (even when swap changes mid-press) and [releaseAll] can let go of everything held.
 */
class MouseOutput(
    private val out: MouseSink,
    private val swapButtons: () -> Boolean,
    private val reverseWheel: () -> Boolean,
) : MouseSink {
    /** Logical button (as pressed) to the host button it went to. */
    private val held = linkedMapOf<Int, Int>()

    override fun move(x: Int, y: Int) = out.move(x, y)

    override fun button(button: Int, pressed: Boolean) {
        if (pressed) {
            if (held.containsKey(button)) return
            val mapped = if (swapButtons()) swap(button) else button
            val alreadyDown = mapped in held.values
            held[button] = mapped
            if (!alreadyDown) out.button(mapped, true)
        } else {
            val mapped = held.remove(button) ?: return
            // Two logical buttons can map to one host button across a swap: release it last.
            if (mapped !in held.values) out.button(mapped, false)
        }
    }

    override fun scroll(amount: Int, horizontal: Boolean) = out.scroll(if (reverseWheel()) -amount else amount, horizontal)

    /** Release every button still held on the host. */
    fun releaseAll() {
        val mapped = held.values.toSet()
        held.clear()
        for (b in mapped) out.button(b, false)
    }

    private fun swap(button: Int) = when (button) {
        1 -> 3
        3 -> 1
        else -> button
    }
}
