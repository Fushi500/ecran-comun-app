package app.ecrancomun

import android.app.Activity
import android.app.Application
import android.os.Bundle

/** Knows which of the app's screens is in front, so the setups can open the viewer from it. */
class App : Application() {
    override fun onCreate() {
        super.onCreate()
        registerActivityLifecycleCallbacks(object : ActivityLifecycleCallbacks {
            override fun onActivityResumed(activity: Activity) = Setups.resumed(activity)

            override fun onActivityPaused(activity: Activity) = Setups.paused(activity)

            override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) {}

            override fun onActivityStarted(activity: Activity) {}

            override fun onActivityStopped(activity: Activity) {}

            override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) {}

            override fun onActivityDestroyed(activity: Activity) {}
        })
    }
}
