package app.ecrancomun

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.Context
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.graphics.Typeface
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.text.InputFilter
import android.text.InputType
import android.util.Log
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.PopupMenu
import android.widget.ProgressBar
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import java.text.DateFormat
import java.util.Date

/**
 * The launcher: paired hosts, pairing, and what to do with each: Mirror (the host's real
 * screen), Extend (an extra screen of it) and Mic + camera. Extend is the default. Also the
 * settings (the update address, this app's build) and the "New version" banner ([Updater]).
 *
 * Dev hook for adb tests, debuggable builds only: extras `host` + `pin` pair first, after
 * a confirmation dialog; `connect` (a fingerprint or `first`) with optional `display`
 * opens the viewer; `synthetic=true` asks for the synthetic codec (frames counted, not
 * decoded); `peripheral=true` opens mode 2 (mic + camera) instead, with `camera=front|back`;
 * `mode=mirror|extend` picks Mirror or Extend (`extend=true` means `mode=extend`), with
 * optional `extend_size=comfortable|large|native`. The hook does not change the saved choice.
 */
class HostsActivity : Activity() {
    private lateinit var list: LinearLayout
    private lateinit var empty: TextView
    private lateinit var progress: ProgressBar
    private lateinit var pairButton: Button
    private lateinit var updateBanner: LinearLayout
    private lateinit var updateText: TextView
    private lateinit var updateButton: Button
    private val updateListener: (UpdateState) -> Unit = { if (alive()) renderUpdate(it) }
    private var hosts: List<HostEntry> = emptyList()
    private var busy = false
    private val dialogs = mutableListOf<AlertDialog>()
    private lateinit var prefs: ViewerPrefs

    /** A mode the viewer asked for (its "Switch to" item), started once the host list is known. */
    private var pendingSwitch: Pair<String, Mode>? = null
    /** The host list was read at least once (a pending switch to an unknown host is dropped then). */
    private var hostsLoaded = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        prefs = ViewerPrefs(this)
        // A switch survives a recreation (rotation) until its probe finished on a live activity.
        pendingSwitch = if (savedInstanceState == null) {
            switchRequest(intent)
        } else {
            savedInstanceState.getString(STATE_SWITCH_HOST)?.let { fp ->
                Mode.parse(savedInstanceState.getString(STATE_SWITCH_MODE))?.let { fp to it }
            }
        }
        val debuggable = applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE != 0
        val hook = if (savedInstanceState == null && debuggable) DevHook.from(intent.extras) else null
        if (hook == null) {
            // The home page is the menu now; this list only runs the adb hook. The viewer's
            // "Switch to" goes to the home page, which opens it through [Setups] (errors show
            // there), so the old list never shows.
            val home = Intent(this, MenuActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            pendingSwitch?.let { (fingerprint, mode) -> MenuActivity.withSwitch(home, fingerprint, mode) }
            startActivity(home)
            finish()
            return
        }
        setContentView(buildLayout())
        setBusy(true)
        Background.run({
            Background.ensureOpen(this)
            HostEntry.parseList(Native.hosts())
        }) { result ->
            if (!alive()) return@run
            setBusy(false)
            result.onSuccess { render(it) }.onFailure { showError(getString(R.string.native_failed, it.readable())) }
            if (result.isSuccess) runHook(hook)
        }
        Updater.start(this)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        // A switch while the adb hook's list is up goes to the home page like any other.
        switchRequest(intent)?.let { (fingerprint, mode) ->
            startActivity(
                MenuActivity.withSwitch(
                    Intent(this, MenuActivity::class.java)
                        .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP),
                    fingerprint,
                    mode,
                ),
            )
            finish()
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        pendingSwitch?.let { (fp, mode) ->
            outState.putString(STATE_SWITCH_HOST, fp)
            outState.putString(STATE_SWITCH_MODE, mode.name.lowercase())
        }
    }

    override fun onDestroy() {
        // A dialog left on a finishing activity would leak its window.
        dialogs.forEach { if (it.isShowing) it.dismiss() }
        dialogs.clear()
        super.onDestroy()
    }

    /** Background results can come back after Back; touch the UI only while alive. */
    private fun alive() = !isFinishing && !isDestroyed

    private fun AlertDialog.Builder.showTracked(): AlertDialog {
        val dialog = create()
        track(dialog)
        dialog.show()
        return dialog
    }

    private fun track(dialog: AlertDialog) {
        dialogs.removeAll { !it.isShowing }
        dialogs += dialog
    }

    /** An intent asking to pair is confirmed by the user first; connecting is not. */
    private fun runHook(hook: DevHook) {
        val addr = hook.pairAddr
        if (addr == null) {
            if (hook.connect != null) connectFromHook(hook)
            return
        }
        AlertDialog.Builder(this)
            .setTitle(getString(R.string.hook_pair_title, addr))
            .setMessage(R.string.hook_pair_message)
            .setPositiveButton(R.string.pair_button) { _, _ ->
                setBusy(true)
                Background.run({
                    val entry = Native.pair(addr, hook.pin.orEmpty())
                    Log.i(TAG, "dev hook paired: $entry")
                    HostEntry.parseList(Native.hosts())
                }) { result ->
                    if (!alive()) return@run
                    setBusy(false)
                    result.onSuccess {
                        render(it)
                        if (hook.connect != null) connectFromHook(hook)
                    }.onFailure { showError(it.readable()) }
                }
            }
            .setNegativeButton(R.string.cancel, null)
            .showTracked()
    }

    override fun onResume() {
        super.onResume()
        if (!busy) refresh()
        Updater.addListener(this, updateListener)
        renderUpdate(Updater.state(this))
        Updater.checkIfDue(this)
    }

    override fun onPause() {
        Updater.removeListener(updateListener)
        super.onPause()
    }

    private fun buildLayout(): View {
        val pad = resources.getDimensionPixelSize(R.dimen.page_padding)
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(pad, pad, pad, pad)
        }
        root.setOnApplyWindowInsetsListener { v, insets ->
            val (l, t, r, b) = systemBarInsets(insets)
            v.setPadding(pad + l, pad + t, pad + r, pad + b)
            insets
        }
        val header = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, 0, 0, pad)
        }
        header.addView(
            TextView(this).apply {
                text = getString(R.string.hosts_title)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 28f)
                setTypeface(typeface, Typeface.BOLD)
                setTextColor(getColor(R.color.text_primary))
            },
            LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
        )
        if (BuildConfig.HAS_RELEASE_KEY) {
            header.addView(TextView(this).apply {
                text = "⚙"
                contentDescription = getString(R.string.settings)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 24f)
                setTextColor(getColor(R.color.text_primary))
                gravity = Gravity.CENTER
                minWidth = resources.getDimensionPixelSize(R.dimen.toolbar_button_min)
                minHeight = resources.getDimensionPixelSize(R.dimen.toolbar_button_min)
                isClickable = true
                setOnClickListener { showSettings() }
            })
        }
        root.addView(header)
        updateBanner = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setBackgroundColor(getColor(R.color.surface))
            val rowPad = resources.getDimensionPixelSize(R.dimen.row_padding)
            setPadding(rowPad, rowPad / 2, rowPad / 2, rowPad / 2)
            visibility = View.GONE
        }
        updateText = TextView(this).apply {
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
            setTextColor(getColor(R.color.text_primary))
        }
        updateBanner.addView(updateText, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        updateButton = Button(this).apply {
            setText(R.string.update_install)
            isAllCaps = false
            setTextColor(getColor(R.color.text_primary))
            backgroundTintList = ColorStateList.valueOf(getColor(R.color.toolbar_button_on))
            setOnClickListener { installUpdate() }
        }
        updateBanner.addView(updateButton)
        root.addView(
            updateBanner,
            LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                bottomMargin = pad
            },
        )
        val middle = FrameLayout(this)
        root.addView(middle, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        list = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        middle.addView(ScrollView(this).apply { addView(list) })
        empty = TextView(this).apply {
            text = getString(R.string.hosts_empty)
            setTextColor(getColor(R.color.text_secondary))
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
            gravity = Gravity.CENTER
            visibility = View.GONE
        }
        middle.addView(empty, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        progress = ProgressBar(this).apply { isIndeterminate = true }
        middle.addView(
            progress,
            FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.CENTER),
        )
        pairButton = Button(this).apply {
            text = getString(R.string.pair_host)
            setOnClickListener { showPairDialog() }
        }
        // Pairing is on the home page now (`app_pair`); this list only runs the adb hook.
        return root
    }

    private fun setBusy(value: Boolean) {
        busy = value
        progress.visibility = if (value) View.VISIBLE else View.GONE
        pairButton.isEnabled = !value
        list.alpha = if (value) 0.5f else 1f
    }

    private fun refresh() {
        Background.run({ Background.ensureOpen(this); HostEntry.parseList(Native.hosts()) }) { result ->
            if (alive()) result.onSuccess { render(it) }
        }
    }

    /** Redraw the rows (button highlights) without touching a pending switch. */
    private fun renderRows() {
        list.removeAllViews()
        for (host in hosts) list.addView(hostRow(host))
    }

    private fun render(entries: List<HostEntry>) {
        hosts = entries
        hostsLoaded = true
        list.removeAllViews()
        empty.visibility = if (entries.isEmpty()) View.VISIBLE else View.GONE
        for (host in entries) list.addView(hostRow(host))
        runPendingSwitch()
    }

    private fun switchRequest(intent: Intent): Pair<String, Mode>? {
        val fingerprint = intent.getStringExtra(EXTRA_SWITCH_HOST) ?: return null
        val mode = Mode.parse(intent.getStringExtra(EXTRA_SWITCH_MODE)) ?: return null
        return fingerprint to mode
    }

    /**
     * Start a switch the viewer asked for. It stays pending while the app is busy and while its
     * own probe runs (cleared when a probe ends on a live activity), so a rotation retries it.
     */
    private fun runPendingSwitch() {
        val (fingerprint, mode) = pendingSwitch ?: return
        if (busy) return
        val host = hosts.firstOrNull { it.fingerprint == fingerprint }
        if (host == null) {
            if (hostsLoaded) pendingSwitch = null
            return
        }
        start(host, mode)
    }

    private fun hostRow(host: HostEntry): View {
        val pad = resources.getDimensionPixelSize(R.dimen.row_padding)
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(pad, pad, pad / 2, pad)
            isClickable = true
            isFocusable = true
            background = obtainStyledAttributes(intArrayOf(android.R.attr.selectableItemBackground)).run {
                getDrawable(0).also { recycle() }
            }
            setOnClickListener {
                if (!busy) open(host, prefs.lastMode(host.fingerprint) ?: Mode.DEFAULT, Origin.MANUAL, resume = true)
            }
        }
        val texts = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        texts.addView(TextView(this).apply {
            text = host.name
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 18f)
            setTextColor(getColor(R.color.text_primary))
        })
        texts.addView(TextView(this).apply {
            text = host.addr
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
            setTextColor(getColor(R.color.text_secondary))
        })
        row.addView(texts, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        // The main station picks Mirror or Extend: no mode buttons here.
        val menu = TextView(this).apply {
            text = "⋮"
            contentDescription = getString(R.string.host_menu)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 24f)
            setTextColor(getColor(R.color.text_primary))
            gravity = Gravity.CENTER
            minWidth = resources.getDimensionPixelSize(R.dimen.toolbar_button_min)
            minHeight = resources.getDimensionPixelSize(R.dimen.toolbar_button_min)
            isClickable = true
            setOnClickListener { v -> if (!busy) showModes(v, host) }
        }
        row.addView(menu)
        return row
    }

    private fun showModes(anchor: View, host: HostEntry) {
        PopupMenu(this, anchor).apply {
            menu.add(0, MODE_MIC, 0, R.string.mode_mic_camera)
            setOnMenuItemClickListener { item ->
                when (item.itemId) {
                    MODE_MIC -> startActivity(PeripheralActivity.intent(this@HostsActivity, host))
                }
                true
            }
            show()
        }
    }

    /** The user chose [mode] for [host]: remember it, then open it. */
    private fun start(host: HostEntry, mode: Mode) {
        prefs.setLastMode(host.fingerprint, mode)
        // Show the new choice at once, even if the probe fails or a picker is cancelled.
        renderRows()
        open(host, mode, Origin.MANUAL)
    }

    /**
     * Probe the host, let [ModeChoice] decide what to open and open it. [wanted] is the saved
     * last display (real screens only) or, with [explicit], a display a test names.
     */
    private fun open(
        host: HostEntry,
        mode: Mode,
        origin: Origin,
        synthetic: Boolean = false,
        wanted: Int? = null,
        explicit: Boolean = false,
        size: ExtenderPreset? = null,
        resume: Boolean = false,
    ) {
        probe(host) { listed ->
            when (val plan = ModeChoice.plan(mode, origin, listed, wanted, explicit, allowMirrorFallback = resume)) {
                is ModeChoice.Plan.MirrorOn -> {
                    showNotice(plan.notice)
                    openViewer(host, plan.display, ViewerActivity.ROLE_STATION, synthetic)
                }
                is ModeChoice.Plan.MirrorPick -> {
                    showNotice(plan.notice)
                    pickDisplay(host, plan.displays, synthetic)
                }
                is ModeChoice.Plan.ExtendOn ->
                    startActivity(ViewerActivity.extenderIntent(this, host, plan.candidates, size))
                is ModeChoice.Plan.Message -> showError(
                    getString(
                        when (plan.problem) {
                            ModeChoice.Problem.NO_DISPLAYS -> R.string.no_displays
                            ModeChoice.Problem.NO_EXTRA_SCREEN -> R.string.no_extra_screen
                        },
                    ),
                )
            }
        }
    }

    private fun showNotice(notice: ModeChoice.Notice?) {
        if (notice == ModeChoice.Notice.FELL_BACK_TO_MIRROR) {
            Toast.makeText(this, R.string.extend_fell_back, Toast.LENGTH_LONG).show()
        }
    }

    private fun probe(host: HostEntry, then: (List<DisplayInfo>) -> Unit) {
        setBusy(true)
        Background.run({ DisplayInfo.parseList(Native.probe(host.fingerprint, 0L)) }) { result ->
            if (!alive()) return@run
            setBusy(false)
            // A pending switch ends with the probe it started (opened, or an error shown).
            pendingSwitch = null
            result.onSuccess(then).onFailure { showError(it.readable()) }
        }
    }

    private fun pickDisplay(host: HostEntry, displays: List<DisplayInfo>, synthetic: Boolean) {
        val labels = displays.map {
            getString(R.string.display_line, it.name.ifBlank { "#${it.id}" }, it.width, it.height, it.refreshHz)
        }.toTypedArray()
        var selected = displays.indexOfFirst { it.id == host.lastDisplay }.coerceAtLeast(0)
        AlertDialog.Builder(this)
            .setTitle(R.string.pick_display)
            .setSingleChoiceItems(labels, selected) { _, which -> selected = which }
            .setPositiveButton(R.string.ok) { _, _ ->
                val display = displays[selected]
                Background.execute { Native.setLastDisplay(host.fingerprint, display.id) }
                openViewer(host, display, ViewerActivity.ROLE_STATION, synthetic)
            }
            .setNegativeButton(R.string.cancel, null)
            .showTracked()
    }

    private fun openViewer(host: HostEntry, display: DisplayInfo, role: Int, synthetic: Boolean) {
        startActivity(ViewerActivity.intent(this, host, display, role, synthetic))
    }

    /** The open "Pair a host" dialog, for its QR scanner's answer. */
    private var pairDialog: PairDialog? = null

    private fun showPairDialog() {
        var dialog: PairDialog? = null
        dialog = PairDialog.show(this, onPaired = { entry ->
            if (!alive()) return@show
            refresh()
            Toast.makeText(this, getString(R.string.paired_with, entry.name), Toast.LENGTH_SHORT).show()
        }, onClose = { if (pairDialog === dialog) pairDialog = null })
        pairDialog = dialog
        track(dialog.dialog)
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (pairDialog?.onActivityResult(requestCode, resultCode, data) == true) return
        super.onActivityResult(requestCode, resultCode, data)
    }

    private fun connectFromHook(hook: DevHook) {
        val target = hook.connect ?: return
        val host = if (target == "first") hosts.firstOrNull() else hosts.firstOrNull { it.fingerprint == target }
        if (host == null) {
            showError(getString(R.string.host_not_found, target))
            return
        }
        if (hook.mode == Mode.EXTEND) {
            open(host, Mode.EXTEND, Origin.MANUAL, size = hook.extendSize)
            return
        }
        if (hook.peripheral) {
            startActivity(PeripheralActivity.intent(this, host, hook.camera))
            return
        }
        open(host, Mode.MIRROR, Origin.MANUAL, hook.synthetic, hook.display ?: host.lastDisplay, explicit = hook.display != null)
    }

    private fun renderUpdate(state: UpdateState) {
        val update = state.available
        updateBanner.visibility = if (update == null) View.GONE else View.VISIBLE
        if (update == null) return
        updateText.text = getString(R.string.update_banner, update.build)
        updateButton.isEnabled = !state.busy
        updateButton.setText(if (state.busy) R.string.update_downloading else R.string.update_install)
    }

    /**
     * Install the offered build. Android needs "Allow from this source" for this app once;
     * without it, send the user to that settings page first.
     */
    private fun installUpdate() {
        val update = Updater.state(this).available ?: return
        if (!packageManager.canRequestPackageInstalls()) {
            AlertDialog.Builder(this)
                .setTitle(R.string.update_allow_title)
                .setMessage(R.string.update_allow_message)
                .setPositiveButton(R.string.update_open_settings) { _, _ ->
                    startActivity(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:$packageName")))
                }
                .setNegativeButton(R.string.cancel, null)
                .showTracked()
            return
        }
        Updater.install(this, update) { message -> showError(getString(R.string.update_install_failed, message)) }
    }

    /** The update address, this app's build and the last update check. */
    private fun showSettings() {
        val pad = resources.getDimensionPixelSize(R.dimen.page_padding)
        val state = Updater.state(this)
        val label = TextView(this).apply {
            setText(R.string.update_address)
            setTextColor(getColor(R.color.text_secondary))
        }
        val address = EditText(this).apply {
            hint = getString(R.string.update_address_hint)
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            isSingleLine = true
            setText(Updater.address(this@HostsActivity))
        }
        val error = TextView(this).apply {
            setTextColor(0xFFFF6B6B.toInt())
            visibility = View.GONE
        }
        val build = TextView(this).apply {
            text = if (Updater.isDevBuild) {
                getString(R.string.this_dev_build, Updater.versionName)
            } else {
                getString(R.string.this_build, Updater.versionCode, Updater.versionName)
            }
            setTextColor(getColor(R.color.text_primary))
            setPadding(0, pad, 0, 0)
        }
        val lastCheck = TextView(this).apply {
            text = if (state.checkedAt == 0L) {
                getString(R.string.update_never_checked)
            } else {
                val time = DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT).format(Date(state.checkedAt))
                getString(R.string.update_last_check, time, state.lastResult)
            }
            setTextColor(getColor(R.color.text_secondary))
            setPadding(0, pad / 2, 0, 0)
        }
        val form = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(pad, pad / 2, pad, 0)
            addView(label)
            addView(address)
            addView(error)
            addView(build)
            addView(lastCheck)
        }
        val dialog = AlertDialog.Builder(this)
            .setTitle(R.string.settings_title)
            .setView(ScrollView(this).apply { addView(form) })
            .setPositiveButton(R.string.save, null)
            .setNeutralButton(R.string.update_check_now, null)
            .setNegativeButton(R.string.cancel, null)
            .create()
        dialog.setOnShowListener {
            val save = { text: String ->
                if (text.isNotBlank() && UpdateUrl.parse(text) == null) {
                    error.setText(R.string.update_address_bad)
                    error.visibility = View.VISIBLE
                    false
                } else {
                    if (text.trim() != Updater.address(this).trim()) Updater.setAddress(this, text)
                    if (text.isNotBlank()) askForNotifications()
                    true
                }
            }
            dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
                if (save(address.text.toString())) dialog.dismiss()
            }
            dialog.getButton(AlertDialog.BUTTON_NEUTRAL).setOnClickListener {
                val text = address.text.toString()
                // A changed address is checked when it is saved.
                val unchanged = text.trim() == Updater.address(this).trim()
                if (text.isNotBlank() && save(text)) {
                    if (unchanged) Updater.check(this)
                    dialog.dismiss()
                }
            }
        }
        track(dialog)
        dialog.show()
    }

    /** The "New version" notification needs this permission on Android 13 and later. */
    private fun askForNotifications() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), REQUEST_NOTIFICATIONS)
        }
    }

    private fun showError(message: String) {
        Log.w(TAG, message)
        if (!alive()) return
        AlertDialog.Builder(this)
            .setTitle(R.string.error_title)
            .setMessage(message)
            .setPositiveButton(R.string.ok, null)
            .showTracked()
    }

    /** Launch extras for adb tests. */
    private data class DevHook(
        val pairAddr: String?,
        val pin: String?,
        val connect: String?,
        val display: Int?,
        val synthetic: Boolean,
        val peripheral: Boolean,
        val camera: String,
        val mode: Mode?,
        val extendSize: ExtenderPreset?,
    ) {
        companion object {
            fun from(extras: Bundle?): DevHook? {
                if (extras == null) return null
                val host = extras.getString("host")
                val pin = extras.getString("pin")
                val connect = extras.getString("connect")
                if (host == null && connect == null) return null
                // `--ei display 1` or `--es display 1` both work.
                @Suppress("DEPRECATION")
                val display = when (val raw = extras.get("display")) {
                    is Int -> raw
                    is String -> raw.toIntOrNull()
                    else -> null
                }
                @Suppress("DEPRECATION")
                val synthetic = when (val raw = extras.get("synthetic")) {
                    is Boolean -> raw
                    is String -> raw.equals("true", ignoreCase = true)
                    else -> false
                }
                @Suppress("DEPRECATION")
                val peripheral = when (val raw = extras.get("peripheral")) {
                    is Boolean -> raw
                    is String -> raw.equals("true", ignoreCase = true)
                    else -> false
                }
                val camera = if (extras.getString("camera") == "back") "back" else "front"
                @Suppress("DEPRECATION")
                val extend = when (val raw = extras.get("extend")) {
                    is Boolean -> raw
                    is String -> raw.equals("true", ignoreCase = true)
                    else -> false
                }
                val mode = Mode.parse(extras.getString("mode")) ?: if (extend) Mode.EXTEND else null
                val extendSize = ExtenderPreset.parse(extras.getString("extend_size"))
                return DevHook(
                    host?.takeIf { pin != null }, pin, connect, display, synthetic, peripheral, camera, mode, extendSize,
                )
            }
        }
    }

    companion object {
        private const val TAG = "EcranComun"
        private const val MODE_MIC = 1
        private const val REQUEST_NOTIFICATIONS = 2
        private const val EXTRA_SWITCH_HOST = "switch_host"
        private const val STATE_SWITCH_HOST = "pending_switch_host"
        private const val STATE_SWITCH_MODE = "pending_switch_mode"
        private const val EXTRA_SWITCH_MODE = "switch_mode"

        /** Back to this screen and straight into [mode] on the host with [fingerprint] (the viewer's switch). */
        fun switchIntent(context: Context, fingerprint: String, mode: Mode): Intent =
            Intent(context, HostsActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
                .putExtra(EXTRA_SWITCH_HOST, fingerprint)
                .putExtra(EXTRA_SWITCH_MODE, mode.name)
    }
}

/** System bar insets as (left, top, right, bottom). */
fun systemBarInsets(insets: WindowInsets): List<Int> =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
        val i = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
        listOf(i.left, i.top, i.right, i.bottom)
    } else {
        @Suppress("DEPRECATION")
        listOf(insets.systemWindowInsetLeft, insets.systemWindowInsetTop, insets.systemWindowInsetRight, insets.systemWindowInsetBottom)
    }
