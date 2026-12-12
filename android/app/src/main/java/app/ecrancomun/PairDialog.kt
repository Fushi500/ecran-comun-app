package app.ecrancomun

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.text.InputFilter
import android.text.InputType
import android.view.View
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView

/**
 * "Pair a computer": the host's address and the 6-digit PIN it shows, paired through [Native.pair],
 * or "Scan QR" ([ScanActivity]) to read both from the host's pairing code and pair at once,
 * trying the code's addresses in order. The menu's home page opens it (`app_pair`); the adb
 * hook's host list too. [onPaired] runs on the UI thread with the new host once the dialog
 * closed; [onClose] runs once whichever way it closed (paired or not).
 *
 * The activity that shows it passes its [Activity.onActivityResult] to [onActivityResult]:
 * the scanner's answer comes back there.
 */
class PairDialog private constructor(
    private val activity: Activity,
    private val onPaired: (HostEntry) -> Unit,
    onClose: () -> Unit,
) {
    private val pad = activity.resources.getDimensionPixelSize(R.dimen.page_padding)
    private val address = EditText(activity).apply {
        hint = activity.getString(R.string.pair_address_hint)
        inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
        textSize = 16f
        isSingleLine = true
    }
    private val pin = EditText(activity).apply {
        hint = activity.getString(R.string.pair_pin_hint)
        inputType = InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_VARIATION_PASSWORD
        filters = arrayOf(InputFilter.LengthFilter(6))
        isSaveEnabled = false
        textSize = 16f
        isSingleLine = true
    }
    private val error = TextView(activity).apply {
        setTextColor(0xFFFF6B6B.toInt())
        accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        visibility = View.GONE
    }
    private val status = TextView(activity).apply { visibility = View.GONE }
    private val busyBar = ProgressBar(activity).apply { visibility = View.GONE }
    private var busy = false

    val dialog: AlertDialog = AlertDialog.Builder(activity)
        .setTitle(R.string.pair_title)
        .setMessage(R.string.pair_instructions)
        .setView(LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(pad, pad / 2, pad, 0)
            addView(address)
            addView(pin)
            addView(error)
            addView(status)
            addView(busyBar)
        })
        .setPositiveButton(R.string.pair_button, null)
        .setNeutralButton(R.string.pair_scan, null)
        .setNegativeButton(R.string.cancel, null)
        .create()

    init {
        pin.setOnEditorActionListener { _, action, _ ->
            if (action == android.view.inputmethod.EditorInfo.IME_ACTION_DONE) {
                pairTyped()
                true
            } else false
        }
        pin.imeOptions = android.view.inputmethod.EditorInfo.IME_ACTION_DONE
        dialog.setOnDismissListener {
            pin.text.clear()
            onClose()
        }
        dialog.setOnShowListener {
            dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener { pairTyped() }
            dialog.getButton(AlertDialog.BUTTON_NEUTRAL).setOnClickListener {
                if (busy) return@setOnClickListener
                error.visibility = View.GONE
                activity.startActivityForResult(ScanActivity.intent(activity), REQUEST_SCAN)
            }
        }
    }

    /** The scanner's answer; true when [requestCode] was ours. */
    fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?): Boolean {
        if (requestCode != REQUEST_SCAN) return false
        if (!alive() || busy) return true
        when (resultCode) {
            Activity.RESULT_OK -> {
                val code = data?.getStringExtra(ScanActivity.EXTRA_CODE)?.let(PairQr::parse)
                if (code == null) {
                    showError(activity.getString(R.string.scan_not_ours))
                } else {
                    pin.setText(code.pin)
                    pair(PairAttempt(code.addrs), code.pin)
                }
            }
            ScanActivity.RESULT_CAMERA_OFF -> showError(activity.getString(R.string.scan_camera_off))
            ScanActivity.RESULT_NO_CAMERA -> showError(activity.getString(R.string.scan_no_camera))
        }
        return true
    }

    private fun pairTyped() {
        if (busy) return
        val addr = address.text.toString().trim()
        val code = pin.text.toString().trim()
        when {
            addr.isEmpty() -> showError(activity.getString(R.string.pair_need_address))
            code.length != 6 || !code.all { it in '0'..'9' } -> showError(activity.getString(R.string.pair_need_pin))
            else -> pair(PairAttempt(listOf(addr)), code)
        }
    }

    private fun pair(attempt: PairAttempt, code: String) {
        address.setText(attempt.address)
        setBusy(true)
        error.visibility = View.GONE
        if (attempt.count > 1) {
            status.text = activity.getString(R.string.pair_trying, attempt.number, attempt.count)
            status.visibility = View.VISIBLE
        }
        Background.run({
            Background.ensureOpen(activity)
            HostEntry.parse(org.json.JSONObject(Native.pair(attempt.address, code)))
        }) { result ->
            if (!alive()) return@run
            result.onSuccess { entry ->
                setBusy(false)
                onPaired(entry)
                dialog.dismiss()
            }.onFailure { failure ->
                val next = attempt.nextAfter(failure)
                if (next != null) {
                    pair(next, code)
                } else {
                    pin.text.clear()
                    setBusy(false)
                    showError(failure.readable())
                }
            }
        }
    }

    private fun setBusy(on: Boolean) {
        busy = on
        busyBar.visibility = if (on) View.VISIBLE else View.GONE
        if (!on) status.visibility = View.GONE
        address.isEnabled = !on
        pin.isEnabled = !on
        dialog.getButton(AlertDialog.BUTTON_POSITIVE)?.isEnabled = !on
        dialog.getButton(AlertDialog.BUTTON_NEUTRAL)?.isEnabled = !on
    }

    private fun showError(text: String) {
        error.text = text
        error.visibility = View.VISIBLE
    }

    private fun alive() = !activity.isFinishing && !activity.isDestroyed && dialog.isShowing

    companion object {
        /** [Activity.startActivityForResult] code for the scanner; the hosts use none like it. */
        const val REQUEST_SCAN = 0x5043

        fun show(activity: Activity, onPaired: (HostEntry) -> Unit, onClose: () -> Unit = {}): PairDialog =
            PairDialog(activity, onPaired, onClose).also { it.dialog.show() }
    }
}
