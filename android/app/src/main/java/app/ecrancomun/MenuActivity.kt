package app.ecrancomun

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import android.os.Handler
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.FrameLayout
import android.widget.TextView
import androidx.webkit.WebViewAssetLoader
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import org.json.JSONObject
import java.io.ByteArrayInputStream
import java.io.IOException
import java.text.DateFormat
import java.util.Date
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/**
 * The setups menu (`docs/setups.md` section 2): the same web UI as the desktop app
 * (`crates/ec-app/ui/`, copied into the assets at build time), served from the app's own
 * origin by [WebViewAssetLoader] and talking to the core through [Bridge] with the desktop
 * control endpoint's JSON. This is the launcher: the home page says who controls this
 * device and what it is now; the main station sets Mirror or Extend, which [Setups] opens in
 * [ViewerActivity].
 *
 * Nothing else loads: a request that is not one of our files gets an empty 403, the pages
 * carry [WebMenu.CSP] (no frames), and the bridge is a web message listener for our origin
 * that answers the main frame only.
 */
open class MenuActivity : Activity() {
    /** The page under `assets/ui/`: the home page (HANDOFF M-Hosts). */
    protected open val page = "home.html"

    private lateinit var web: WebView
    private lateinit var bridge: Bridge
    private var listening = false
    private val main = Handler(Looper.getMainLooper())

    /** The desktop pushes the state every second while the menu is visible; so does this. */
    private val push = object : Runnable {
        override fun run() {
            bridge.pushState()
            bridge.pushUpdate()
            main.postDelayed(this, PUSH_MS)
        }
    }

    private val updates: (UpdateState) -> Unit = { bridge.pushUpdate() }

    /** A mode switch the viewer asked for, run once this page is in front. */
    private var pendingSwitch: Pair<String, Mode>? = null

    @SuppressLint("SetJavaScriptEnabled")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) pendingSwitch = switchOf(intent)
        val files = WebViewAssetLoader.AssetsPathHandler(this)
        // Only `assets/ui/` is served, never the rest of the assets.
        val assets = WebViewAssetLoader.Builder()
            .addPathHandler(WebMenu.PATH) { path -> files.handle("ui/$path") }
            .build()
        web = WebView(this).apply {
            settings.javaScriptEnabled = true
            // The panel remembers its last "Shows" choice per device in localStorage.
            settings.domStorageEnabled = true
            settings.allowFileAccess = false
            settings.allowContentAccess = false
            settings.setSupportMultipleWindows(false)
            setBackgroundColor(getColor(R.color.background))
            webViewClient = object : WebViewClient() {
                override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse {
                    if (!WebMenu.isOurs(request.url.toString())) return forbidden()
                    val response = assets.shouldInterceptRequest(request.url)
                    if (response?.data == null) return forbidden()
                    if (response.mimeType == "text/html") {
                        response.responseHeaders =
                            (response.responseHeaders ?: emptyMap()) + ("Content-Security-Policy" to WebMenu.CSP)
                    }
                    return response
                }

                // Nothing but the menu's own pages ever loads here.
                override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean =
                    !WebMenu.isOurs(request.url.toString())
            }
        }
        bridge = Bridge(this, web)
        if (WebViewFeature.isFeatureSupported(WebViewFeature.WEB_MESSAGE_LISTENER)) {
            WebViewCompat.addWebMessageListener(web, BRIDGE, setOf(WebMenu.ORIGIN_RULE)) { _, message, _, isMainFrame, _ ->
                if (isMainFrame) bridge.receive(message.data)
            }
            listening = true
            setContentView(buildLayout(web))
            web.loadUrl(WebMenu.ORIGIN + page)
        } else {
            // Without a listener the page cannot reach the core safely: say what to update.
            val note = TextView(this).apply {
                setText(R.string.menu_needs_webview)
                setTextColor(getColor(R.color.text_primary))
                val pad = resources.getDimensionPixelSize(R.dimen.page_padding)
                setPadding(pad, pad, pad, pad)
            }
            setContentView(buildLayout(note))
        }
        // The launcher: updates are checked from here (and their notice asks once).
        Updater.start(this)
    }

    private fun forbidden() =
        WebResourceResponse("text/plain", "utf-8", 403, "Forbidden", emptyMap(), ByteArrayInputStream(ByteArray(0)))

    /** [content] over the full screen, inside the system bars. */
    private fun buildLayout(content: View): View {
        val root = FrameLayout(this).apply {
            setBackgroundColor(getColor(R.color.background))
            setOnApplyWindowInsetsListener { v, insets ->
                val (l, t, r, b) = systemBarInsets(insets)
                v.setPadding(l, t, r, b)
                insets
            }
        }
        root.addView(content, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        return root
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        switchOf(intent)?.let { pendingSwitch = it }
    }

    override fun onResume() {
        super.onResume()
        // In front now ([Setups] opens viewers only from the app in front).
        pendingSwitch?.let { (fingerprint, mode) -> Setups.switchMode(fingerprint, mode) }
        pendingSwitch = null
        web.onResume()
        // No page to push the state to without the bridge.
        if (listening) main.post(push)
        Updater.addListener(this, updates)
        Updater.checkIfDue(this)
    }

    override fun onPause() {
        Updater.removeListener(updates)
        main.removeCallbacks(push)
        web.onPause()
        super.onPause()
    }

    /** The open "Pair a host" dialog, closed with the activity so its window does not leak. */
    private var pairDialog: PairDialog? = null

    /**
     * Opens "Pair a host" (the page's `app_pair`); [done] gets the paired host's name, or null
     * when the dialog closed without pairing. One dialog at a time: a second call before the
     * first one's dismiss listener ran answers null at once.
     */
    fun showPair(done: (String?) -> Unit) {
        // Cleared only by its own dismiss listener, which Android posts after `dismiss()`.
        if (pairDialog != null || isFinishing || isDestroyed) {
            done(null)
            return
        }
        var paired: String? = null
        var dialog: PairDialog? = null
        dialog = PairDialog.show(
            this,
            onPaired = { entry -> paired = entry.name },
            onClose = {
                if (pairDialog === dialog) pairDialog = null
                done(paired)
            },
        )
        pairDialog = dialog
    }

    /** The pair dialog's QR scanner answers here. */
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (pairDialog?.onActivityResult(requestCode, resultCode, data) == true) return
        super.onActivityResult(requestCode, resultCode, data)
    }

    override fun onDestroy() {
        pairDialog?.dialog?.dismiss()
        main.removeCallbacks(push)
        bridge.close()
        if (listening && WebViewFeature.isFeatureSupported(WebViewFeature.WEB_MESSAGE_LISTENER)) {
            WebViewCompat.removeWebMessageListener(web, BRIDGE)
        }
        web.destroy()
        super.onDestroy()
    }

    /**
     * The page's `window.EcranComunBridge`. [receive] gets `{id, name, args}` from the main
     * frame on the UI thread and checks the page is still ours; the native call runs on
     * this bridge's own thread (never the UI thread, and never behind a slow probe or
     * handover on [Background]), and the reply goes back through `backend._resolve`. Names
     * starting with `app_` are the app's own, as on the desktop.
     */
    class Bridge(private val activity: MenuActivity, private val web: WebView) {
        private val work = Executors.newSingleThreadExecutor { r -> Thread(r, "ec-menu").apply { isDaemon = true } }
        // A slow GitHub request must not delay connecting to a computer or switching screens.
        private val updateWork = Executors.newSingleThreadExecutor { r -> Thread(r, "ec-releases").apply { isDaemon = true } }
        private val releases = PublicUpdates(BuildConfig.VERSION_NAME)
        private val main = Handler(Looper.getMainLooper())
        private val pushing = AtomicBoolean(false)

        @Volatile
        private var closed = false

        fun receive(message: String?) {
            if (message == null || closed || !WebMenu.isOurs(web.url)) return
            val request = runCatching { JSONObject(message) }.getOrNull() ?: return
            val id = request.optLong("id", -1)
            val name = request.optString("name")
            if (id < 0 || name.isEmpty()) return
            when (name) {
                "app_close" -> {
                    resolve(id, NULL_REPLY)
                    activity.finish()
                }
                "app_open_main" -> {
                    activity.startActivity(Intent(activity, MenuActivity::class.java))
                    resolve(id, NULL_REPLY)
                }
                // The quick menu sizes its window on the desktop; here it is a full screen.
                "app_fit" -> resolve(id, NULL_REPLY)
                // The native core runs inside the app: "Start the station" is Start.
                "app_start_station" -> forward(id, "start", JSONObject.NULL)
                "app_open_screen" -> {
                    val args = request.optJSONObject("args")
                    val host = args?.optString("host").orEmpty()
                    if (host.isEmpty()) {
                        reject(id, activity.getString(R.string.error_title))
                    } else {
                        Setups.openScreen(host, args?.optString("mode").orEmpty(), args?.optInt("place", 2) ?: 2)
                        resolve(id, NULL_REPLY)
                    }
                }
                "app_open_peripheral" -> openPeripheral(id, request.optJSONObject("args")?.optString("host").orEmpty())
                "app_update_check" -> publicUpdate(id)
                "app_update_download" -> publicUpdate(id, request.optJSONObject("args")?.optString("version").orEmpty())
                "app_update_install" -> installUpdate(id)
                "app_open_install_settings" -> {
                    activity.startActivity(
                        Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:${activity.packageName}")),
                    )
                    resolve(id, NULL_REPLY)
                }
                "app_update_save" -> saveUpdates(id, request.optJSONObject("args"))
                "app_pair" -> activity.showPair { name ->
                    resolve(id, JSONObject().put("value", name ?: JSONObject.NULL).toString())
                    if (name != null) pushState()
                }
                else -> forward(id, name, request.opt("args") ?: JSONObject.NULL)
            }
        }

        /** The public build offers an explicit check, followed by a separate download. */
        private fun publicUpdate(id: Long, version: String? = null) {
            if (BuildConfig.HAS_RELEASE_KEY) {
                reject(id, activity.getString(R.string.update_manual_unavailable))
                return
            }
            updateWork.execute {
                if (closed) return@execute
                val reply = try {
                    if (version == null) {
                        JSONObject().put("value", releases.check()).toString()
                    } else {
                        releases.downloadTo(activity.applicationContext, version)
                        NULL_REPLY
                    }
                } catch (e: Exception) {
                    val reason = when {
                        e is PublicUpdates.NoOffer -> R.string.update_check_again
                        version != null -> R.string.update_queue_failed
                        e is PublicUpdates.RateLimited -> R.string.update_github_busy
                        e is IOException -> R.string.update_github_failed
                        else -> R.string.update_release_invalid
                    }
                    JSONObject().put("error", activity.getString(reason)).toString()
                }
                main.post { resolve(id, reply) }
            }
        }

        /** Mic + camera on [fingerprint] (`PeripheralActivity`), once the host list is read. */
        private fun openPeripheral(id: Long, fingerprint: String) {
            work.execute {
                val host = runCatching {
                    Background.ensureOpen(activity)
                    HostEntry.parseList(Native.hosts()).firstOrNull { it.fingerprint == fingerprint }
                }.getOrNull()
                main.post {
                    if (host == null) {
                        reject(id, activity.getString(R.string.host_not_found, fingerprint.take(8)))
                    } else {
                        activity.startActivity(PeripheralActivity.intent(activity, host))
                        resolve(id, NULL_REPLY)
                    }
                }
            }
        }

        /**
         * Installs the offered build. Android needs "Allow from this source" once: without it
         * the page gets `allow_installs` and shows its dialog. A failed install comes back as
         * the `update_failed` event.
         */
        private fun installUpdate(id: Long) {
            val update = Updater.state(activity).available
            when {
                update == null -> resolve(id, NULL_REPLY)
                !activity.packageManager.canRequestPackageInstalls() -> reject(id, "allow_installs")
                else -> {
                    Updater.install(activity, update) { message ->
                        run(WebMenu.emit("update_failed", JSONObject.quote(message)))
                    }
                    resolve(id, NULL_REPLY)
                }
            }
        }

        /** Saves the update address (empty turns updates off) and checks when asked. */
        private fun saveUpdates(id: Long, args: JSONObject?) {
            val text = args?.optString("address").orEmpty().trim()
            if (text.isNotEmpty() && UpdateUrl.parse(text) == null) {
                reject(id, activity.getString(R.string.update_address_bad))
                return
            }
            val unchanged = text == Updater.address(activity).trim()
            if (!unchanged) Updater.setAddress(activity, text)
            if (text.isNotEmpty()) {
                activity.askForNotifications()
                if (unchanged && args?.optBoolean("check") == true) Updater.check(activity)
            }
            resolve(id, NULL_REPLY)
            pushUpdate()
        }

        /** The `update` event: the offered build, a running download, and the settings lines. */
        fun pushUpdate() {
            if (closed) return
            val state = Updater.state(activity)
            val build = if (Updater.isDevBuild) {
                activity.getString(R.string.this_dev_build, Updater.versionName)
            } else {
                activity.getString(R.string.this_build, Updater.versionCode, Updater.versionName)
            }
            val lastCheck = if (state.checkedAt == 0L) {
                activity.getString(R.string.update_never_checked)
            } else {
                val time = DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT).format(Date(state.checkedAt))
                activity.getString(R.string.update_last_check, time, state.lastResult)
            }
            val event = JSONObject()
                .put("enabled", BuildConfig.HAS_RELEASE_KEY)
                .put("available", state.available?.let { JSONObject().put("build", "b${it.build}") } ?: JSONObject.NULL)
                .put("busy", state.busy)
                .put("address", Updater.address(activity))
                .put("build_text", build)
                .put("last_check_text", lastCheck)
            run(WebMenu.emit("update", event.toString()))
        }

        private fun reject(id: Long, message: String) = resolve(id, JSONObject().put("error", message).toString())

        private fun forward(id: Long, name: String, args: Any) {
            val call = JSONObject().put("name", name).put("args", args).toString()
            work.execute {
                val reply = runCatching {
                    Background.ensureOpen(activity)
                    Native.controlCall(call)
                }.getOrElse { JSONObject().put("error", it.readable()).toString() }
                main.post {
                    resolve(id, reply)
                    if (name != "state") pushState()
                }
            }
        }

        /** Sends the current state to the page (skipped while one is on its way). */
        fun pushState() {
            if (closed || !pushing.compareAndSet(false, true)) return
            work.execute {
                val event = runCatching {
                    Background.ensureOpen(activity)
                    Native.controlState()
                }.getOrElse { JSONObject().put("ok", false).put("error", it.readable()).toString() }
                main.post {
                    pushing.set(false)
                    run(WebMenu.emit("state", event))
                }
            }
        }

        private fun resolve(id: Long, reply: String) = run(WebMenu.resolve(id, reply))

        /** Runs [script] in the page, only while the page is still ours. */
        private fun run(script: String) {
            if (closed || !WebMenu.isOurs(web.url)) return
            web.evaluateJavascript(script, null)
        }

        fun close() {
            closed = true
            work.shutdown()
            updateWork.shutdownNow()
        }

        private companion object {
            const val NULL_REPLY = "{\"value\":null}"
        }
    }

    /** The "New version" notification needs this permission on Android 13 and later. */
    fun askForNotifications() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), REQUEST_NOTIFICATIONS)
        }
    }

    companion object {
        private const val EXTRA_SWITCH_HOST = "switch_host"
        private const val EXTRA_SWITCH_MODE = "switch_mode"

        /** [intent] carrying the viewer's "Switch to [mode]" on [fingerprint]. */
        fun withSwitch(intent: Intent, fingerprint: String, mode: Mode): Intent =
            intent.putExtra(EXTRA_SWITCH_HOST, fingerprint).putExtra(EXTRA_SWITCH_MODE, mode.name)

        private fun switchOf(intent: Intent?): Pair<String, Mode>? {
            val fingerprint = intent?.getStringExtra(EXTRA_SWITCH_HOST) ?: return null
            val mode = Mode.parse(intent.getStringExtra(EXTRA_SWITCH_MODE)) ?: return null
            return fingerprint to mode
        }

        private const val REQUEST_NOTIFICATIONS = 7
        private const val PUSH_MS = 1_000L
        private const val BRIDGE = "EcranComunBridge"
    }
}

/**
 * The Quick Settings tile's page. Phones and tablets do not set the screens themselves (the
 * main station does), so the tile opens the same home page: who controls this device, and
 * "Or pick one here".
 */
class QuickMenuActivity : MenuActivity()
