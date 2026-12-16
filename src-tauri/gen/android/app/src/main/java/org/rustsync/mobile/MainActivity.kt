package org.rustsync.mobile

import android.os.Bundle
import android.content.res.Configuration
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import android.net.wifi.WifiManager
import android.view.View
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.activity.enableEdgeToEdge

class MainActivity : TauriActivity() {
  private var discoveryLock: WifiManager.MulticastLock? = null

  private var browser: WebView? = null

  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    browser = webView
    onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
      override fun handleOnBackPressed() {
        webView.evaluateJavascript("window.androidBack?.()") { handled ->
          if (handled == "false") moveTaskToBack(true)
        }
      }
    })
  }

  private fun updateSystemTheme(config: Configuration) {
    val dark = (config.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES
    browser?.evaluateJavascript(
      "window.rustSyncDark = $dark; window.dispatchEvent(new Event('rustsync-theme'))", null
    )
  }

  override fun onWebViewHistoryChanged(webView: WebView) {
    super.onWebViewHistoryChanged(webView)
    updateSystemTheme(resources.configuration)
  }

  override fun onConfigurationChanged(newConfig: Configuration) {
    super.onConfigurationChanged(newConfig)
    updateSystemTheme(newConfig)
  }

  override fun onStart() {
    super.onStart()
    // Some Wi-Fi drivers filter multicast while the app is listening.
    discoveryLock = runCatching {
      applicationContext.getSystemService(WifiManager::class.java)
        ?.createMulticastLock("RustSync:Discovery")?.apply { acquire() }
    }.getOrNull()
  }

  override fun onStop() {
    discoveryLock?.let { if (it.isHeld) it.release() }
    discoveryLock = null
    super.onStop()
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    val content = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      val padding = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout() or
          WindowInsetsCompat.Type.ime()
      )
      view.setPadding(padding.left, padding.top, padding.right, padding.bottom)
      WindowInsetsCompat.CONSUMED
    }
    ViewCompat.requestApplyInsets(content)
  }
}
