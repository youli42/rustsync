package org.rustsync.mobile

import android.os.Bundle
import android.content.Intent
import android.net.Uri
import android.content.res.Configuration
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import android.net.wifi.WifiManager
import android.view.View
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.activity.enableEdgeToEdge

class MainActivity : TauriActivity() {
  private val networkRequest = registerForActivityResult(
    androidx.activity.result.contract.ActivityResultContracts.RequestPermission()
  ) {
    browser?.evaluateJavascript("window.dispatchEvent(new Event('rustsync-network-permission'))", null)
  }

  internal fun requestNetworkAccess(permission: String) = networkRequest.launch(permission)

  private var discoveryLock: WifiManager.MulticastLock? = null

  private var browser: WebView? = null

  @Volatile internal var incoming: Pair<String,List<Uri>>? = null

  @Suppress("DEPRECATION")
  private fun receive(intent: Intent) {
    if (intent.action != Intent.ACTION_SEND && intent.action != Intent.ACTION_SEND_MULTIPLE) return
    val items = runCatching {
      val streams = if (intent.action == Intent.ACTION_SEND_MULTIPLE)
        intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM).orEmpty()
      else listOfNotNull(intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM))
      streams.ifEmpty { intent.clipData?.let { clip ->
        (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
      }.orEmpty() }.distinct()
    }.getOrDefault(emptyList())
    if (items.isEmpty()) return
    incoming = java.util.UUID.randomUUID().toString() to items
    browser?.evaluateJavascript("window.dispatchEvent(new Event('rustsync-incoming'))", null)
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    receive(intent)
  }

  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    browser = webView
    onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
      override fun handleOnBackPressed() {
        webView.evaluateJavascript("!document.dispatchEvent(new Event('rustsync-back', { cancelable: true }))") { handled ->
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
    // Settings can return without changing WebView visibility (multi-window).
    browser?.evaluateJavascript("window.dispatchEvent(new Event('rustsync-network-permission'))", null)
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
    if (savedInstanceState == null) receive(intent)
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
