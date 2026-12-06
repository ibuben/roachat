package org.roachat.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

/**
 * Keeps the app's process alive in the background, so the Rust node (started by the
 * activity, in this same process) stays connected and receives messages: "push" without
 * a push server. Type remoteMessaging: no daily time limit, unlike dataSync.
 *
 * It does not start the node itself: after a reboot or a force stop the user opens the
 * app once.
 */
class RoachatService : Service() {
  companion object {
    private const val CHANNEL = "roachat_background"
    private const val NOTIFICATION_ID = 1
    /** New messages: pops up over other apps, with the system sound. Rust posts to it. */
    const val MESSAGES_CHANNEL = "messages"

    fun ensureMessageChannel(context: Context) {
      if (Build.VERSION.SDK_INT < 26) return
      val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
      if (nm.getNotificationChannel(MESSAGES_CHANNEL) != null) return
      val ch = NotificationChannel(MESSAGES_CHANNEL, context.getString(R.string.channel_messages), NotificationManager.IMPORTANCE_HIGH)
      ch.description = context.getString(R.string.channel_messages_desc)
      ch.enableVibration(true)
      ch.lockscreenVisibility = Notification.VISIBILITY_PRIVATE
      // Sound: the channel's default, i.e. the system notification sound.
      nm.createNotificationChannel(ch)
    }

    fun start(context: Context) {
      try {
        ContextCompat.startForegroundService(context, Intent(context, RoachatService::class.java))
      } catch (e: Exception) {
        // E.g. started from the background on Android 12+: the app still works while open.
        Logger.warn("Roachat: background service not started: $e")
      }
    }
  }

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    val type = if (Build.VERSION.SDK_INT >= 34) {
      ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING
    } else {
      0
    }
    try {
      ServiceCompat.startForeground(this, NOTIFICATION_ID, notification(), type)
    } catch (e: Exception) {
      Logger.warn("Roachat: startForeground failed: $e")
      stopSelf()
      return START_NOT_STICKY
    }
    // Not sticky: restarted without the activity, the process would have no node anyway.
    return START_NOT_STICKY
  }

  private fun notification(): Notification {
    val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
    if (Build.VERSION.SDK_INT >= 26 && nm.getNotificationChannel(CHANNEL) == null) {
      val ch = NotificationChannel(CHANNEL, getString(R.string.channel_background), NotificationManager.IMPORTANCE_MIN)
      ch.description = getString(R.string.channel_background_desc)
      ch.setShowBadge(false)
      nm.createNotificationChannel(ch)
    }
    val open = PendingIntent.getActivity(
      this,
      0,
      Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
      PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    )
    return NotificationCompat.Builder(this, CHANNEL)
      .setSmallIcon(R.drawable.ic_stat_roachat)
      .setContentTitle(getString(R.string.background_title))
      .setContentText(getString(R.string.background_text))
      .setContentIntent(open)
      .setOngoing(true)
      .setPriority(NotificationCompat.PRIORITY_MIN)
      .setCategory(NotificationCompat.CATEGORY_SERVICE)
      .build()
  }
}
