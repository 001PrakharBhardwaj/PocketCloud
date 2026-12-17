package app.pocketcloud

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.provider.Settings
import androidx.activity.enableEdgeToEdge
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    // Android 13+ asks before an app may show notifications; the one that
    // says PocketCloud is running is how it keeps running.
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
      ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
    ) {
      ActivityCompat.requestPermissions(this, arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
    }
    NodeService.start(this)
    askToRunInBackground()
  }

  /**
   * Ask once to be left out of battery optimisation: without it, Android (and
   * vivo's own battery saver even more) pauses PocketCloud while the screen is
   * off, and the phone drops out of your cloud.
   */
  @SuppressLint("BatteryLife")
  private fun askToRunInBackground() {
    val prefs = getSharedPreferences("pocketcloud", Context.MODE_PRIVATE)
    val power = getSystemService(Context.POWER_SERVICE) as PowerManager
    if (prefs.getBoolean("asked_battery", false) || power.isIgnoringBatteryOptimizations(packageName)) {
      return
    }
    prefs.edit().putBoolean("asked_battery", true).apply()
    try {
      startActivity(
        Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:$packageName"))
      )
    } catch (e: Exception) {
      // Some phones don't offer this screen; the guide explains the settings.
    }
  }
}
