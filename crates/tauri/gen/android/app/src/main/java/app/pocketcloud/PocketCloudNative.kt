package app.pocketcloud

/** PocketCloud's Rust side, which the background service starts. */
object PocketCloudNative {
  init {
    System.loadLibrary("pocketcloud_tauri")
  }

  /** Start PocketCloud for the app's data folder `dataDir` (harmless if it runs). */
  @JvmStatic
  external fun start(dataDir: String)
}
