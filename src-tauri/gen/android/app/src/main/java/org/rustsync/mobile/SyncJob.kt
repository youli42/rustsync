package org.rustsync.mobile

import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.util.Log

// The normal Tauri scheduler owns live sessions. This periodic job can also
// start in a fresh process after Android has reclaimed the activity.
class SyncJob : JobService() {
    companion object {
        private const val ID = 48222
        fun configure(context: Context, enabled: Boolean): Boolean {
            val jobs = context.getSystemService(JobScheduler::class.java)
            if (!enabled) {
                jobs.cancel(ID)
                return true
            }
            if (jobs.getPendingJob(ID) != null) return true
            val job = JobInfo.Builder(ID, ComponentName(context, SyncJob::class.java))
                .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                .setPeriodic(15 * 60 * 1000L)
                .build()
            return jobs.schedule(job) == JobScheduler.RESULT_SUCCESS
        }
    }

    private external fun sync(state: String, shared: String): Int
    private external fun cancel()
    private var current: JobParameters? = null
    private val main = Handler(Looper.getMainLooper())

    override fun onStartJob(params: JobParameters): Boolean {
        current = params
        Thread({
            val result = runCatching {
                System.loadLibrary("rustsync_app")
                val shared = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                    Environment.isExternalStorageManager()
                ) Environment.getExternalStorageDirectory().absolutePath else ""
                sync(dataDir.absolutePath, shared)
            }.getOrElse {
                Log.e("RustSyncJob", "Background sync unavailable", it)
                -1
            }
            main.post {
                if (current === params) {
                    current = null
                    Log.i("RustSyncJob", "Completed repositories: $result")
                    jobFinished(params, result < 0)
                }
            }
        }, "RustSyncJob").start()
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        current = null
        runCatching { cancel() }
        return true
    }
}
