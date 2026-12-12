package app.ecrancomun

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.drawable.GradientDrawable
import android.os.Handler
import android.os.Looper
import android.util.AttributeSet
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.widget.LinearLayout
import android.widget.TextView
import kotlin.math.abs

/** Lays children out left to right, wrapping to a new line when the width runs out. */
class FlowLayout @JvmOverloads constructor(context: Context, attrs: AttributeSet? = null) : ViewGroup(context, attrs) {
    var gap = (4 * resources.displayMetrics.density).toInt()

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val maxWidth = MeasureSpec.getSize(widthMeasureSpec) - paddingLeft - paddingRight
        var x = 0
        var y = 0
        var lineHeight = 0
        var widest = 0
        for (i in 0 until childCount) {
            val child = getChildAt(i)
            if (child.visibility == GONE) continue
            measureChild(child, widthMeasureSpec, heightMeasureSpec)
            if (x > 0 && x + child.measuredWidth > maxWidth) {
                x = 0
                y += lineHeight + gap
                lineHeight = 0
            }
            x += child.measuredWidth + gap
            widest = maxOf(widest, x)
            lineHeight = maxOf(lineHeight, child.measuredHeight)
        }
        val width = if (MeasureSpec.getMode(widthMeasureSpec) == MeasureSpec.EXACTLY) {
            MeasureSpec.getSize(widthMeasureSpec)
        } else {
            widest + paddingLeft + paddingRight
        }
        setMeasuredDimension(width, y + lineHeight + paddingTop + paddingBottom)
    }

    override fun onLayout(changed: Boolean, l: Int, t: Int, r: Int, b: Int) {
        val maxWidth = r - l - paddingLeft - paddingRight
        var x = 0
        var y = 0
        var lineHeight = 0
        for (i in 0 until childCount) {
            val child = getChildAt(i)
            if (child.visibility == GONE) continue
            if (x > 0 && x + child.measuredWidth > maxWidth) {
                x = 0
                y += lineHeight + gap
                lineHeight = 0
            }
            child.layout(
                paddingLeft + x,
                paddingTop + y,
                paddingLeft + x + child.measuredWidth,
                paddingTop + y + child.measuredHeight,
            )
            x += child.measuredWidth + gap
            lineHeight = maxOf(lineHeight, child.measuredHeight)
        }
    }
}

/**
 * The virtual mouse (touch mode option, design `M-Viewer-Help`): a light floating body with
 * left and right buttons and a wheel strip between them on top, and a "drag to move" area
 * under them. Dragging the body moves it; after 7 s untouched it shrinks and fades, and a
 * touch brings it back. The buttons are 48 dp wide; the wheel strip is narrower on purpose.
 */
@SuppressLint("ViewConstructor")
class VirtualMouseView(
    context: Context,
    private val onButton: (button: Int, pressed: Boolean) -> Unit,
    private val onScroll: (amount: Int) -> Unit,
) : LinearLayout(context) {
    private val ui = Ui(context)
    private val density = resources.displayMetrics.density
    private val main = Handler(Looper.getMainLooper())
    /** Buttons pressed here and not yet released. */
    private val pressed = mutableSetOf<Int>()
    private val shrink = Runnable {
        animate().scaleX(0.7f).scaleY(0.7f).alpha(0.5f).setDuration(200).start()
    }

    init {
        orientation = VERTICAL
        contentDescription = context.getString(R.string.virtual_mouse)
        background = GradientDrawable().apply {
            setColor(context.getColor(R.color.ec_vm_body))
            val top = ui.dpf(58)
            val bottom = ui.dpf(50)
            cornerRadii = floatArrayOf(top, top, top, top, bottom, bottom, bottom, bottom)
        }
        clipToOutline = true
        elevation = ui.dpf(8)
        val buttons = LinearLayout(context).apply { orientation = HORIZONTAL }
        buttons.addView(part("L", 1), LayoutParams(ui.dp(48), LayoutParams.MATCH_PARENT))
        buttons.addView(line(), LayoutParams(ui.dp(1), LayoutParams.MATCH_PARENT))
        buttons.addView(wheel(), LayoutParams(ui.dp(18), LayoutParams.MATCH_PARENT))
        buttons.addView(line(), LayoutParams(ui.dp(1), LayoutParams.MATCH_PARENT))
        buttons.addView(part("R", 3), LayoutParams(ui.dp(48), LayoutParams.MATCH_PARENT))
        addView(buttons, LayoutParams(LayoutParams.WRAP_CONTENT, ui.dp(56)))
        addView(line(), LayoutParams(LayoutParams.MATCH_PARENT, ui.dp(1)))
        addView(ui.text(context.getString(R.string.virtual_mouse_drag), 11f, color = R.color.ec_offline).apply {
            gravity = Gravity.CENTER
        }, LayoutParams(LayoutParams.MATCH_PARENT, ui.dp(72)))
        setOnTouchListener(DragBody())
        wake()
    }

    private fun line(): View = View(context).apply { setBackgroundColor(context.getColor(R.color.ec_muted)) }

    /** Back to full size; shrinks again after 7 s. */
    fun wake() {
        main.removeCallbacks(shrink)
        animate().cancel()
        scaleX = 1f
        scaleY = 1f
        alpha = 1f
        main.postDelayed(shrink, 7_000)
    }

    /** Release any button still held (mode switch, hidden, session stopping). */
    fun releaseButtons() {
        val buttons = pressed.toList()
        pressed.clear()
        for (b in buttons) onButton(b, false)
    }

    override fun onDetachedFromWindow() {
        main.removeCallbacks(shrink)
        releaseButtons()
        super.onDetachedFromWindow()
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun part(label: String, button: Int): TextView = ui.text(label, 12f, 600, R.color.ec_vm_text).apply {
        gravity = Gravity.CENTER
        setOnTouchListener { _, e ->
            wake()
            when (e.actionMasked) {
                MotionEvent.ACTION_DOWN -> if (pressed.add(button)) onButton(button, true)
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> if (pressed.remove(button)) onButton(button, false)
            }
            true
        }
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun wheel(): View = View(context).apply {
        setBackgroundColor(context.getColor(R.color.ec_vm_wheel))
        contentDescription = context.getString(R.string.virtual_mouse_wheel)
        var lastY = 0f
        var rest = 0f
        val step = 12 * density
        setOnTouchListener { _, e ->
            wake()
            when (e.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    lastY = e.rawY
                    rest = 0f
                }
                MotionEvent.ACTION_MOVE -> {
                    rest += e.rawY - lastY
                    lastY = e.rawY
                    // Natural direction: dragging down scrolls up, one notch per step.
                    while (abs(rest) >= step) {
                        onScroll(if (rest > 0) 120 else -120)
                        rest -= if (rest > 0) step else -step
                    }
                }
            }
            true
        }
    }

    private inner class DragBody : OnTouchListener {
        private var startX = 0f
        private var startY = 0f
        private var viewX = 0f
        private var viewY = 0f

        @SuppressLint("ClickableViewAccessibility")
        override fun onTouch(v: View, e: MotionEvent): Boolean {
            wake()
            when (e.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    startX = e.rawX
                    startY = e.rawY
                    viewX = translationX
                    viewY = translationY
                }
                MotionEvent.ACTION_MOVE -> {
                    translationX = viewX + e.rawX - startX
                    translationY = viewY + e.rawY - startY
                }
            }
            return true
        }
    }
}

/** A ScrollView no taller than [maxHeight] pixels (0 = no limit). */
class MaxHeightScrollView @JvmOverloads constructor(context: Context, attrs: AttributeSet? = null) :
    android.widget.ScrollView(context, attrs) {
    var maxHeight = 0
        set(value) {
            if (field != value) {
                field = value
                requestLayout()
            }
        }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val spec = if (maxHeight > 0) {
            val size = MeasureSpec.getSize(heightMeasureSpec)
            val cap = if (MeasureSpec.getMode(heightMeasureSpec) == MeasureSpec.UNSPECIFIED) maxHeight else minOf(size, maxHeight)
            MeasureSpec.makeMeasureSpec(cap, MeasureSpec.AT_MOST)
        } else {
            heightMeasureSpec
        }
        super.onMeasure(widthMeasureSpec, spec)
    }
}
