package app.pocketcloud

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
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import java.io.File

/**
 * Keeps PocketCloud running while its screen is closed: Android lets a
 * foreground service (one that shows a notification) keep going. The phone
 * then stays online in your cloud, stores files and hands them out.
 */
class NodeService : Service() {
  private var wakeLock: PowerManager.WakeLock? = null

  companion object {
    private const val CHANNEL = "pocketcloud"
    private const val NOTIFICATION_ID = 1

    /** Start the service (from the screen, or when the phone starts). */
    fun start(context: Context) {
      ContextCompat.startForegroundService(context, Intent(context, NodeService::class.java))
    }

    /** Whether this phone has joined a cloud (then it should run at startup). */
    fun isSetUp(context: Context): Boolean =
      File(context.dataDir, "pocketcloud/device/config.json").exists()
  }

  override fun onBind(intent: Intent?): IBinder? = null

  override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
    val type =
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE else 0
    ServiceCompat.startForeground(this, NOTIFICATION_ID, notification(), type)
    // Heartbeats and transfers go on while the screen is off.
    if (wakeLock == null) {
      val power = getSystemService(Context.POWER_SERVICE) as PowerManager
      wakeLock = power.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "PocketCloud::node").apply {
        setReferenceCounted(false)
        acquire()
      }
    }
    PocketCloudNative.start(dataDir.absolutePath)
    // Started again by the system if it has to stop it.
    return START_STICKY
  }

  override fun onDestroy() {
    wakeLock?.let { if (it.isHeld) it.release() }
    wakeLock = null
    super.onDestroy()
  }

  private fun notification(): Notification {
    val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
      val channel = NotificationChannel(CHANNEL, "PocketCloud running", NotificationManager.IMPORTANCE_LOW)
      channel.description = "Shown while PocketCloud keeps this phone in your cloud"
      manager.createNotificationChannel(channel)
    }
    val open = PendingIntent.getActivity(
      this, 0, Intent(this, MainActivity::class.java),
      PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
    )
    return NotificationCompat.Builder(this, CHANNEL)
      .setSmallIcon(R.drawable.ic_stat_pocketcloud)
      .setContentTitle("PocketCloud")
      .setContentText("This phone is part of your cloud")
      .setContentIntent(open)
      .setOngoing(true)
      .setPriority(NotificationCompat.PRIORITY_LOW)
      .build()
  }
}
