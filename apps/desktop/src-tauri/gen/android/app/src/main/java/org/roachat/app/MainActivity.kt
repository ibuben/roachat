package org.roachat.app

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import android.content.res.Configuration
import android.net.wifi.WifiManager
import android.os.Bundle
import android.view.View
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  // Android drops incoming multicast on Wi-Fi unless a lock is held; mDNS (LAN peer discovery) needs it.
  private var multicastLock: WifiManager.MulticastLock? = null

  override fun onCreate(savedInstanceState: Bundle?) {
    super.onCreate(savedInstanceState)
    // Android 15+ always draws edge-to-edge: pad the WebView clear of the system bars,
    // and of the keyboard, so the message box stays visible while typing.
    // Dark status/nav icons on the light theme, light icons on the dark one.
    val night = (resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
      Configuration.UI_MODE_NIGHT_YES
    WindowCompat.getInsetsController(window, window.decorView).apply {
      isAppearanceLightStatusBars = !night
      isAppearanceLightNavigationBars = !night
    }
    // With 3-button navigation Android lays a contrast scrim over the nav bar (black on
    // the dark theme): let the window background (the app's colour) show through instead.
    if (Build.VERSION.SDK_INT >= 29) window.isNavigationBarContrastEnforced = false
    val root = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
      val bars = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout()
      )
      val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
      v.setPadding(bars.left, bars.top, bars.right, maxOf(bars.bottom, ime.bottom))
      WindowInsetsCompat.CONSUMED
    }
    try {
      val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
      multicastLock = wifi.createMulticastLock("roachat-mdns").apply {
        setReferenceCounted(false)
        acquire()
      }
    } catch (_: Exception) {
      // Not fatal: the app works without LAN discovery.
    }
    // Runtime permissions, asked in one go:
    // - notifications: new messages, and the background service's own (Android 13+);
    // - local network: Android 17+ drops LAN traffic (direct P2P with a PC on the same
    //   Wi-Fi, mDNS) of apps without it; peers then only meet through relays.
    val wanted = mutableListOf<String>()
    if (Build.VERSION.SDK_INT >= 33) wanted += Manifest.permission.POST_NOTIFICATIONS
    if (Build.VERSION.SDK_INT >= 37) wanted += ACCESS_LOCAL_NETWORK
    val missing = wanted.filter {
      ContextCompat.checkSelfPermission(this, it) != PackageManager.PERMISSION_GRANTED
    }
    if (missing.isNotEmpty()) {
      ActivityCompat.requestPermissions(this, missing.toTypedArray(), 1)
    }
    RoachatService.ensureMessageChannel(this)
    RoachatService.start(this)
    askBatteryExemptionOnce()
  }

  /** Battery optimisation can cut the network in deep sleep: ask once to be left out of it. */
  @SuppressLint("BatteryLife")
  private fun askBatteryExemptionOnce() {
    val prefs = getSharedPreferences("roachat", Context.MODE_PRIVATE)
    if (prefs.getBoolean("asked_battery", false)) return
    val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
    if (pm.isIgnoringBatteryOptimizations(packageName)) return
    prefs.edit().putBoolean("asked_battery", true).apply()
    try {
      startActivity(
        Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:$packageName"))
      )
    } catch (_: Exception) {
      // Some firmwares have no such screen.
    }
  }

  // Back on the first screen: hide the app instead of finishing the activity. When the
  // activity is destroyed Tauri ends the whole process, and with it the node and the
  // background service: no more messages until the user opens the app again.
  @Deprecated("Called by WryActivity's back callback when the WebView can't go back")
  override fun onBackPressed() {
    moveTaskToBack(true)
  }

  private companion object {
    const val ACCESS_LOCAL_NETWORK = "android.permission.ACCESS_LOCAL_NETWORK"
  }

  override fun onDestroy() {
    multicastLock?.release()
    super.onDestroy()
  }
}
