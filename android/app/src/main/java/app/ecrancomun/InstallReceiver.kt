package app.ecrancomun

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.os.Build
import android.util.Log
import android.widget.Toast

/**
 * The system installer's answer to [Updater]'s session. First it asks for the user's
 * confirmation (the system's Install screen, opened by [Updater.confirmInstall]); after that it reports
 * success (Android closes the app while it replaces it) or why it failed (for example an APK signed
 * with another key).
 */
class InstallReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)
        val message = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)
        val session = intent.getIntExtra(PackageInstaller.EXTRA_SESSION_ID, -1)
        when (status) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                val confirm = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableExtra(Intent.EXTRA_INTENT)
                }
                if (confirm == null) {
                    Updater.installFinished(context, context.getString(R.string.update_install_failed, "no confirmation screen"))
                    return
                }
                // From the foreground activity at once; in the background via a notification.
                Updater.confirmInstall(context, session, confirm)
            }
            PackageInstaller.STATUS_SUCCESS -> {
                Updater.sessionFinished(context, session)
                Updater.installFinished(context, null)
            }
            else -> {
                Updater.sessionFinished(context, session)
                val text = context.getString(R.string.update_install_failed, message ?: "status $status")
                Log.w(TAG, text)
                Toast.makeText(context, text, Toast.LENGTH_LONG).show()
                Updater.installFinished(context, text)
            }
        }
    }

    private companion object {
        const val TAG = "EcranComun"
    }
}
