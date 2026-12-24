package com.unrealjune.ursa.core

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.util.Log
import kotlinx.coroutines.CompletableDeferred

/**
 * Keeps the process running, and the CPU awake, while long work (uploads, deletes, saves) goes on
 * with the app off screen. It does no work itself: that is the app's (`src/core/running.ts`), whose
 * JavaScript runs on without an activity for as long as the process does. Without it Android freezes the process
 * moments after the app leaves the screen, in the middle of a file.
 *
 * It can only be started while the app is on screen (Android 12+). Android 15+ stops it after six
 * hours in the background; the upload queue is on disk, so the rest goes up when the app is next
 * opened.
 */
class WorkService : Service() {
  private var wakeLock: PowerManager.WakeLock? = null

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    if (!wanted) {
      stopSelf()
      return START_NOT_STICKY
    }
    try {
      startForeground(NOTIFICATION, notification(), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
    } catch (e: RuntimeException) {
      // The app left the screen before the service came up, or today's six hours are spent.
      Log.w(TAG, "working without a foreground service", e)
      stopSelf()
      return START_NOT_STICKY
    }
    if (wakeLock == null) {
      wakeLock =
        getSystemService(PowerManager::class.java)
          .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "ursa:work")
          .apply { setReferenceCounted(false) }
    }
    instance = this
    stayAwake()
    return START_NOT_STICKY
  }

  /** Android 15+: the time a data sync may run in the background is used up. */
  override fun onTimeout(startId: Int, fgsType: Int) {
    Log.w(TAG, "out of background time; work continues when the app is opened")
    stopSelf()
  }

  override fun onDestroy() {
    if (instance === this) instance = null
    wakeLock?.release()
    wakeLock = null
    super.onDestroy()
  }

  /** Renewed as the work moves, so work that hangs does not hold the CPU awake for good. */
  private fun stayAwake() {
    wakeLock?.acquire(AWAKE_MS)
  }

  private fun notification(): Notification {
    val manager = getSystemService(NotificationManager::class.java)
    manager.createNotificationChannel(NotificationChannel(CHANNEL, "Progress", NotificationManager.IMPORTANCE_LOW))
    val open =
      packageManager.getLaunchIntentForPackage(packageName)?.let {
        PendingIntent.getActivity(this, 0, it, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
      }
    return Notification.Builder(this, CHANNEL)
      .setSmallIcon(if (upload) android.R.drawable.stat_sys_upload else android.R.drawable.stat_notify_sync)
      .setContentTitle(title)
      .setProgress(total, done, total == 0)
      .setContentIntent(open)
      .setCategory(Notification.CATEGORY_PROGRESS)
      .setOnlyAlertOnce(true)
      .setOngoing(true)
      .build()
  }

  companion object {
    private const val TAG = "UrsaWork"
    private const val CHANNEL = "work"
    private const val NOTIFICATION = 1
    private const val AWAKE_MS = 10 * 60_000L
    private const val RENEW_MS = 60_000L

    /** Everything below but [renewedAt] is only touched on the main thread. */
    private val main = Handler(Looper.getMainLooper())
    private var instance: WorkService? = null
    private var wanted = false
    private var title = ""
    private var done = 0
    private var total = 0
    private var upload = false

    @Volatile private var renewedAt = 0L

    /** Work is running: starts the service, or updates its notification. */
    fun show(context: Context, title: String, done: Int, total: Int, upload: Boolean) {
      val app = context.applicationContext
      main.post {
        wanted = true
        this.title = title
        this.done = done
        this.total = total
        this.upload = upload
        val running = instance
        if (running != null) {
          running.getSystemService(NotificationManager::class.java).notify(NOTIFICATION, running.notification())
          running.stayAwake()
          return@post
        }
        try {
          // Not startForegroundService: that crashes the app if the work ends, and stops the
          // service, before it has come up. The app is on screen here, so a plain start is allowed.
          app.startService(Intent(app, WorkService::class.java))
        } catch (e: IllegalStateException) {
          Log.w(TAG, "the app is off screen; no foreground service", e)
        }
      }
    }

    fun stop(context: Context) {
      val app = context.applicationContext
      main.post {
        wanted = false
        app.stopService(Intent(app, WorkService::class.java))
      }
    }

    /** The work moved: a long file outlasts one wake lock. Cheap enough for every progress event. */
    fun moved() {
      val now = SystemClock.elapsedRealtime()
      if (now - renewedAt < RENEW_MS) return
      renewedAt = now
      main.post { instance?.stayAwake() }
    }

    /** Returns once the phone has a network, at once when it already does. */
    suspend fun awaitNetwork(context: Context) {
      val manager = context.getSystemService(ConnectivityManager::class.java)
      val up = CompletableDeferred<Unit>()
      val callback =
        object : ConnectivityManager.NetworkCallback() {
          override fun onAvailable(network: Network) {
            up.complete(Unit)
          }
        }
      manager.registerDefaultNetworkCallback(callback)
      try {
        up.await()
      } finally {
        manager.unregisterNetworkCallback(callback)
      }
    }
  }
}
