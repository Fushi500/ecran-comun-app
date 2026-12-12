package app.ecrancomun

import android.animation.ValueAnimator
import android.content.Context
import android.content.res.ColorStateList
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.text.TextUtils
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.view.animation.LinearInterpolator
import android.widget.Checkable
import android.widget.FrameLayout
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.RadioButton
import android.widget.Switch
import android.widget.TextView
import kotlin.math.roundToInt

/**
 * The design's look for the native screens (UI handoff, dark theme): palette from
 * `res/values/colors.xml`, Inter and JetBrains Mono from `res/font`, and the small widgets
 * the viewer and the mic + camera screen share. Every touch target is at least 48 dp.
 */
class Ui(val context: Context) {
    private val density = context.resources.displayMetrics.density

    fun dp(value: Number): Int = (value.toFloat() * density).roundToInt()

    fun dpf(value: Number): Float = value.toFloat() * density

    fun color(id: Int): Int = context.getColor(id)

    /** Inter at [weight] (400, 500, 600 or 700). */
    fun inter(weight: Int): Typeface = Typeface.create(fonts(context).inter, weight, false)

    /** JetBrains Mono 500: the quality monitor and the mic and camera stats only. */
    fun mono(): Typeface = fonts(context).mono

    fun text(
        text: CharSequence = "",
        sp: Float = 15f,
        weight: Int = 400,
        color: Int = R.color.ec_text,
        mono: Boolean = false,
    ): TextView = TextView(context).apply {
        this.text = text
        setTextSize(TypedValue.COMPLEX_UNIT_SP, sp)
        typeface = if (mono) mono() else inter(weight)
        setTextColor(color(color))
        includeFontPadding = false
    }

    /** An uppercase section label: 13 sp, 600, letter spacing 0.06 em, muted. */
    fun sectionLabel(text: CharSequence, sp: Float = 13f): TextView =
        text(text.toString().uppercase(), sp, 600, R.color.ec_muted).apply { letterSpacing = 0.06f }

    fun rounded(fill: Int, radiusDp: Number, stroke: Int? = null, strokeDp: Number = 1): GradientDrawable =
        GradientDrawable().apply {
            setColor(fill)
            cornerRadius = dpf(radiusDp)
            if (stroke != null) setStroke(dp(strokeDp), stroke)
        }

    fun oval(fill: Int, stroke: Int? = null, strokeDp: Number = 1): GradientDrawable = GradientDrawable().apply {
        shape = GradientDrawable.OVAL
        setColor(fill)
        if (stroke != null) setStroke(dp(strokeDp), stroke)
    }

    /** [content] with a touch ripple clipped to [clip] (or to the content). */
    fun ripple(content: Drawable?, clip: Drawable? = null, onLight: Boolean = false): RippleDrawable =
        RippleDrawable(
            ColorStateList.valueOf(color(if (onLight) R.color.ec_ripple_on_light else R.color.ec_ripple)),
            content,
            clip ?: content ?: mask(0),
        )

    /** The shape a ripple is clipped to (only its shape counts, not its color). */
    fun mask(radiusDp: Number): GradientDrawable = rounded(color(R.color.ec_text), radiusDp)

    fun ovalMask(): GradientDrawable = oval(color(R.color.ec_text))

    fun icon(res: Int, sizeDp: Number, tint: Int = R.color.ec_text): ImageView = ImageView(context).apply {
        setImageResource(res)
        imageTintList = ColorStateList.valueOf(color(tint))
        layoutParams = LinearLayout.LayoutParams(dp(sizeDp), dp(sizeDp))
        importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
    }

    /** A 48 dp round icon button of the pill bar; [on] shows the selected tint. */
    fun pillButton(res: Int, description: CharSequence, onClick: (View) -> Unit): ImageButton =
        ImageButton(context).apply {
            setImageResource(res)
            contentDescription = description
            scaleType = ImageView.ScaleType.CENTER
            setPillButtonOn(this, false)
            setOnClickListener { onClick(it) }
            layoutParams = LinearLayout.LayoutParams(dp(48), dp(48))
        }

    fun setPillButtonOn(button: ImageButton, on: Boolean) {
        button.background = ripple(
            if (on) oval(color(R.color.ec_selected_bg)) else null,
            ovalMask(),
        )
        button.imageTintList = ColorStateList.valueOf(color(if (on) R.color.ec_accent_tint_text else R.color.ec_text))
    }

    /** The floating pill: rgba(21,23,28,0.94), 1 dp border, fully round. */
    fun pill(): LinearLayout = LinearLayout(context).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        background = rounded(color(R.color.ec_bar_bg), 30, color(R.color.ec_border))
        setPadding(dp(6), dp(4), dp(6), dp(4))
        isClickable = true
    }

    fun pillDivider(): View = View(context).apply {
        setBackgroundColor(color(R.color.ec_border_strong))
        layoutParams = LinearLayout.LayoutParams(dp(1), dp(24)).apply { setMargins(dp(4), 0, dp(4), 0) }
    }

    /** The round accent button ([sizeDp] 56 on phones, 60 on tablets). */
    fun roundButton(sizeDp: Int, onClick: () -> Unit): ImageButton = ImageButton(context).apply {
        background = ripple(oval(color(R.color.ec_accent)), onLight = true)
        imageTintList = ColorStateList.valueOf(color(R.color.ec_on_accent))
        scaleType = ImageView.ScaleType.CENTER
        elevation = dpf(8)
        setOnClickListener { onClick() }
        layoutParams = FrameLayout.LayoutParams(dp(sizeDp), dp(sizeDp))
    }

    /** A 48 dp key cap; [on] is the accent fill, [dim] the darker key of the extra rows. */
    fun keyCap(label: CharSequence, on: Boolean, dim: Boolean = false, onClick: () -> Unit): TextView =
        text(label, 14f, 600, if (on) R.color.ec_on_accent else R.color.ec_text).apply {
            gravity = Gravity.CENTER
            minWidth = dp(48)
            minHeight = dp(48)
            setPadding(dp(10), 0, dp(10), 0)
            styleKeyCap(this, on, dim)
            isClickable = true
            setOnClickListener { onClick() }
        }

    fun styleKeyCap(view: View, on: Boolean, dim: Boolean = false) {
        val fill = when {
            on -> color(R.color.ec_accent)
            dim -> color(R.color.ec_card)
            else -> color(R.color.ec_raised)
        }
        val stroke = if (on) color(R.color.ec_accent) else color(R.color.ec_border_strong)
        view.background = ripple(rounded(fill, 9, stroke), onLight = on)
        if (view is TextView) view.setTextColor(color(if (on) R.color.ec_on_accent else R.color.ec_text))
        if (view is ImageView) view.imageTintList = ColorStateList.valueOf(color(if (on) R.color.ec_on_accent else R.color.ec_text))
    }

    /**
     * The segmented control: an inset track with one selected item. [accent] fills the
     * selection with the accent; otherwise with the selected tint (mic + camera screen).
     * Each item is a (label, optional caption) pair.
     */
    fun segmented(
        items: List<Pair<String, String?>>,
        selected: Int,
        accent: Boolean = true,
        onPick: (Int) -> Unit,
    ): LinearLayout {
        val track = LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            background = rounded(color(R.color.ec_inset), 12)
            setPadding(dp(3), dp(3), dp(3), dp(3))
        }
        val views = items.mapIndexed { index, (label, caption) ->
            LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL
                gravity = Gravity.CENTER
                minimumHeight = dp(48)
                setPadding(dp(2), dp(4), dp(2), dp(4))
                addView(text(label, 14f, 500, R.color.ec_control_text).apply {
                    gravity = Gravity.CENTER
                    maxLines = 1
                    ellipsize = TextUtils.TruncateAt.END
                })
                if (caption != null) {
                    addView(text(caption, 11f, 400, R.color.ec_control_text).apply {
                        gravity = Gravity.CENTER
                        alpha = 0.85f
                        maxLines = 1
                        setPadding(0, dp(1), 0, 0)
                    })
                }
                isClickable = true
                accessibilityDelegate = radioDelegate
                setOnClickListener {
                    // The chosen item again changes nothing (no stream restart).
                    if (isSelected) return@setOnClickListener
                    styleSegments(track, index, accent)
                    onPick(index)
                }
            }
        }
        for ((i, v) in views.withIndex()) {
            track.addView(v, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1f).apply {
                if (i > 0) leftMargin = dp(3)
            })
        }
        styleSegments(track, selected, accent)
        return track
    }

    private fun styleSegments(track: LinearLayout, selected: Int, accent: Boolean) {
        for (i in 0 until track.childCount) {
            val item = track.getChildAt(i) as LinearLayout
            val on = i == selected
            item.isSelected = on
            item.background = ripple(
                if (on) rounded(color(if (accent) R.color.ec_accent else R.color.ec_selected_bg), 9) else null,
                mask(9),
                onLight = on && accent,
            )
            val fg = when {
                on && accent -> R.color.ec_on_accent
                on -> R.color.ec_accent_tint_text
                else -> R.color.ec_control_text
            }
            for (j in 0 until item.childCount) {
                val t = item.getChildAt(j) as TextView
                t.setTextColor(color(fg))
                if (j == 0) t.typeface = inter(if (on) 600 else 500)
            }
        }
    }

    /** A checkbox row (min 48 dp): a 22 dp box, a title and an optional caption. */
    fun checkRow(title: CharSequence, caption: CharSequence?, checked: Boolean, onChange: (Boolean) -> Unit): CheckRow =
        CheckRow(this, title, caption, checked, onChange)

    /** A radio list: one row per (title, caption); [onPick] gets the index. */
    fun radioList(items: List<Pair<String, String?>>, selected: Int, onPick: (Int) -> Unit): LinearLayout {
        val list = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL }
        fun style() {
            for (i in 0 until list.childCount) {
                val row = list.getChildAt(i) as LinearLayout
                val on = row.isSelected
                row.getChildAt(0).background = radioDot(on, 20)
            }
        }
        for ((index, item) in items.withIndex()) {
            val row = optionRow(item.first, item.second, radioDot(index == selected, 20)).apply {
                isSelected = index == selected
                accessibilityDelegate = radioDelegate
                setOnClickListener {
                    if (isSelected) return@setOnClickListener
                    for (i in 0 until list.childCount) list.getChildAt(i).isSelected = i == index
                    style()
                    onPick(index)
                }
            }
            list.addView(row)
        }
        return list
    }

    /** A radio mark: a 2 dp ring, or a thick accent ring when on. */
    fun radioDot(on: Boolean, sizeDp: Int): GradientDrawable = oval(
        0,
        color(if (on) R.color.ec_accent else R.color.ec_control_off),
        if (on) sizeDp * 0.3f else 2,
    ).apply { setSize(dp(sizeDp), dp(sizeDp)) }

    /** A row of the options sheet: [mark] (22 dp box or 20 dp dot), then title and caption. */
    fun optionRow(title: CharSequence, caption: CharSequence?, mark: Drawable): LinearLayout =
        LinearLayout(context).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            minimumHeight = dp(48)
            isClickable = true
            background = ripple(null, mask(8))
            addView(View(context).apply { background = mark }, LinearLayout.LayoutParams(dp(22), dp(22)).apply {
                rightMargin = dp(14)
            })
            val texts = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL }
            texts.addView(text(title, 15f))
            if (!caption.isNullOrEmpty()) {
                texts.addView(text(caption, 12f, 400, R.color.ec_muted).apply { setPadding(0, dp(2), 0, 0) })
            }
            addView(texts, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        }

    /** A checkbox mark: an accent box with a check, or an outlined box. */
    fun checkBox(on: Boolean, sizeDp: Int = 22, radiusDp: Int = 6): Drawable {
        val box = rounded(
            if (on) color(R.color.ec_accent) else 0,
            radiusDp,
            color(if (on) R.color.ec_accent else R.color.ec_control_off),
            2,
        ).apply { setSize(dp(sizeDp), dp(sizeDp)) }
        if (!on) return box
        val check = context.getDrawable(R.drawable.ec_ic_check)!!.mutate().apply { setTint(color(R.color.ec_on_accent)) }
        val inset = dp(sizeDp) / 5
        return android.graphics.drawable.LayerDrawable(arrayOf(box, check)).apply {
            setLayerInset(1, inset, inset, inset, inset)
        }
    }

    /** A small rounded tag (Mirror, Extend). */
    fun tag(text: CharSequence): TextView = text(text, 11f, 600, R.color.ec_control_text).apply {
        background = rounded(color(R.color.ec_tag_bg), 11)
        gravity = Gravity.CENTER_VERTICAL
        minHeight = dp(22)
        setPadding(dp(8), 0, dp(8), 0)
    }

    /** The primary button: accent fill, 10 dp radius, 600 weight. */
    fun primaryButton(label: CharSequence, heightDp: Int = 52, onClick: () -> Unit): TextView =
        text(label, 16f, 600, R.color.ec_on_accent).apply {
            gravity = Gravity.CENTER
            minHeight = dp(heightDp)
            minWidth = dp(120)
            setPadding(dp(20), 0, dp(20), 0)
            background = ripple(rounded(color(R.color.ec_accent), 10), onLight = true)
            isClickable = true
            setOnClickListener { onClick() }
        }

    /** A text button of a dialog; [danger] is the red one, [filled] the accent one. */
    fun dialogButton(label: CharSequence, filled: Boolean = false, danger: Boolean = false, onClick: () -> Unit): TextView =
        text(
            label,
            15f,
            600,
            when {
                filled -> R.color.ec_on_accent
                danger -> R.color.ec_danger_text
                else -> R.color.ec_control_text
            },
        ).apply {
            gravity = Gravity.CENTER
            minHeight = dp(48)
            minWidth = dp(48)
            setPadding(dp(if (filled) 16 else 12), 0, dp(if (filled) 16 else 12), 0)
            background = if (filled) {
                ripple(rounded(color(R.color.ec_accent), 10), onLight = true)
            } else {
                ripple(null, mask(10))
            }
            isClickable = true
            setOnClickListener { onClick() }
        }

    /** Equal columns of [cells], [gapDp] apart; each row is as tall as its tallest cell. */
    fun grid(columns: Int, gapDp: Int, cells: List<View>): LinearLayout {
        val grid = LinearLayout(context).apply { orientation = LinearLayout.VERTICAL }
        for ((rowIndex, row) in cells.chunked(columns).withIndex()) {
            val line = LinearLayout(context).apply { orientation = LinearLayout.HORIZONTAL }
            for (i in 0 until columns) {
                val cell = row.getOrNull(i) ?: View(context)
                line.addView(cell, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.MATCH_PARENT, 1f).apply {
                    if (i > 0) leftMargin = dp(gapDp)
                })
            }
            grid.addView(line, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                if (rowIndex > 0) topMargin = dp(gapDp)
            })
        }
        return grid
    }

    /** A gesture card of the help panel. */
    fun gestureCard(title: CharSequence, body: CharSequence): LinearLayout = LinearLayout(context).apply {
        orientation = LinearLayout.VERTICAL
        background = rounded(color(R.color.ec_card), 12, color(R.color.ec_border))
        setPadding(dp(12), dp(10), dp(12), dp(10))
        addView(text(title, 13f, 600))
        addView(text(body, 12f, 400, R.color.ec_muted).apply {
            setLineSpacing(0f, 1f)
            setPadding(0, dp(2), 0, 0)
        })
    }

    companion object {
        private class Fonts(val inter: Typeface, val mono: Typeface)

        @Volatile
        private var cached: Fonts? = null

        private fun fonts(context: Context): Fonts = cached ?: synchronized(this) {
            cached ?: Fonts(
                context.resources.getFont(R.font.inter),
                context.resources.getFont(R.font.jetbrains_mono_medium),
            ).also { cached = it }
        }

        /** Says "radio button, selected" for a segment or radio row. */
        private val radioDelegate = object : View.AccessibilityDelegate() {
            override fun onInitializeAccessibilityNodeInfo(host: View, info: AccessibilityNodeInfo) {
                super.onInitializeAccessibilityNodeInfo(host, info)
                info.className = RadioButton::class.java.name
                info.markChecked(host.isSelected)
            }
        }
    }
}

/** Marks a node checkable and [on] or off (the boolean setter is deprecated from API 36). */
fun AccessibilityNodeInfo.markChecked(on: Boolean) {
    isCheckable = true
    if (android.os.Build.VERSION.SDK_INT >= 36) {
        setChecked(if (on) AccessibilityNodeInfo.CHECKED_STATE_TRUE else AccessibilityNodeInfo.CHECKED_STATE_FALSE)
    } else {
        @Suppress("DEPRECATION")
        isChecked = on
    }
}

/** A checkbox row that keeps its own state; see [Ui.checkRow]. */
class CheckRow(
    private val ui: Ui,
    title: CharSequence,
    caption: CharSequence?,
    checked: Boolean,
    private val onChange: (Boolean) -> Unit,
) : LinearLayout(ui.context), Checkable {
    private var on = checked
    private val box: View

    init {
        val row = ui.optionRow(title, caption, ui.checkBox(checked))
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        minimumHeight = ui.dp(48)
        background = row.background
        box = row.getChildAt(0)
        while (row.childCount > 0) {
            val child = row.getChildAt(0)
            val params = child.layoutParams
            row.removeViewAt(0)
            addView(child, params)
        }
        isClickable = true
        setOnClickListener { toggle() }
    }

    override fun isChecked(): Boolean = on

    override fun setChecked(checked: Boolean) {
        if (checked == on) return
        on = checked
        box.background = ui.checkBox(on)
        onChange(on)
    }

    override fun toggle() {
        isChecked = !on
    }

    override fun onInitializeAccessibilityNodeInfo(info: AccessibilityNodeInfo) {
        super.onInitializeAccessibilityNodeInfo(info)
        info.className = android.widget.CheckBox::class.java.name
        info.markChecked(on)
    }
}

/** The design's spinner: a ring in [track] with a quarter in [head], turning. */
class SpinnerView(context: Context, private var track: Int, private var head: Int, strokeDp: Float) : View(context) {
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = strokeDp * resources.displayMetrics.density
    }
    private val box = RectF()
    private val spin = ValueAnimator.ofFloat(0f, 360f).apply {
        duration = 900
        repeatCount = ValueAnimator.INFINITE
        interpolator = LinearInterpolator()
        addUpdateListener { rotation = it.animatedValue as Float }
    }

    init {
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
    }

    fun setColors(track: Int, head: Int) {
        if (track == this.track && head == this.head) return
        this.track = track
        this.head = head
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        val inset = paint.strokeWidth / 2
        box.set(inset, inset, width - inset, height - inset)
        paint.color = track
        canvas.drawOval(box, paint)
        paint.color = head
        canvas.drawArc(box, -135f, 90f, false, paint)
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (visibility == VISIBLE) spin.start()
    }

    override fun onDetachedFromWindow() {
        spin.cancel()
        super.onDetachedFromWindow()
    }

    override fun onVisibilityChanged(changedView: View, visibility: Int) {
        super.onVisibilityChanged(changedView, visibility)
        if (!isAttachedToWindow) return
        if (isShown) {
            if (!spin.isStarted) spin.start()
        } else {
            spin.cancel()
        }
    }
}

/**
 * A large on/off tile (mic + camera): accent when on, card when off, with an icon, a title
 * and On / Off. Reads as a switch to accessibility services.
 */
class ToggleTile(
    private val ui: Ui,
    private val iconRes: Int,
    private val title: String,
    private val onLabel: String,
    private val offLabel: String,
    private val onChange: (Boolean) -> Unit,
) : LinearLayout(ui.context), Checkable {
    private var on = true
    private var compact = false
    private val iconView = ui.icon(iconRes, 30)
    private val titleView = ui.text(title, 18f, 700)
    private val stateView = ui.text(onLabel, 13f, 500)

    init {
        orientation = VERTICAL
        isClickable = true
        addView(iconView)
        addView(View(context), LayoutParams(1, 0, 1f))
        addView(titleView)
        addView(stateView, LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
            topMargin = ui.dp(2)
        })
        setOnClickListener { toggle() }
        style()
    }

    /** Smaller for the landscape layout: 26 dp icon, 17 sp title, 14 dp padding. */
    fun setCompact(compact: Boolean) {
        this.compact = compact
        val size = ui.dp(if (compact) 26 else 30)
        iconView.layoutParams = LayoutParams(size, size)
        titleView.setTextSize(TypedValue.COMPLEX_UNIT_SP, if (compact) 17f else 18f)
        val p = ui.dp(if (compact) 14 else 18)
        setPadding(p, p, p, p)
        style()
    }

    override fun isChecked(): Boolean = on

    override fun setChecked(checked: Boolean) {
        if (checked == on) return
        on = checked
        style()
        onChange(on)
    }

    override fun toggle() {
        isChecked = !on
    }

    private fun style() {
        val radius = if (compact) 18 else 20
        background = if (on) {
            ui.ripple(ui.rounded(ui.color(R.color.ec_accent), radius), onLight = true)
        } else {
            ui.ripple(ui.rounded(ui.color(R.color.ec_card), radius, ui.color(R.color.ec_border)))
        }
        val fg = ui.color(if (on) R.color.ec_on_accent else R.color.ec_text)
        iconView.imageTintList = ColorStateList.valueOf(fg)
        titleView.setTextColor(fg)
        stateView.text = if (on) onLabel else offLabel
        stateView.setTextColor(if (on) fg else ui.color(R.color.ec_muted))
        stateView.typeface = ui.inter(if (on) 500 else 400)
    }

    override fun onInitializeAccessibilityNodeInfo(info: AccessibilityNodeInfo) {
        super.onInitializeAccessibilityNodeInfo(info)
        info.className = Switch::class.java.name
        info.markChecked(on)
        info.text = title
    }
}
