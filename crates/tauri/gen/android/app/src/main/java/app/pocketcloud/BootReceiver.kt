package app.pocketcloud

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** When the phone starts, PocketCloud starts too (once the phone has joined a cloud). */
class BootReceiver : BroadcastReceiver() {
  override fun onReceive(context: Context, intent: Intent) {
    if (intent.action == Intent.ACTION_BOOT_COMPLETED && NodeService.isSetUp(context)) {
      NodeService.start(context)
    }
  }
}
