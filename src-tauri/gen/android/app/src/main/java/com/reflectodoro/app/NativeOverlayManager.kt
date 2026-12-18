package com.reflectodoro.app

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.PixelFormat
import android.graphics.Rect
import android.media.AudioManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Gravity
import android.view.View
import android.view.ViewTreeObserver
import android.view.WindowManager
import android.webkit.JavascriptInterface
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.webkit.WebSettingsCompat
import androidx.webkit.WebViewFeature
import app.tauri.plugin.Channel

/** Owns the "draw over other apps" break overlay -- a plain WebView added
 * directly to WindowManager (TYPE_APPLICATION_OVERLAY), not one of Tauri's
 * own windows. This is what lets the break screen survive the user pressing
 * Home or switching apps: a WindowManager overlay isn't tied to any
 * Activity's lifecycle the way the single-Activity Tauri webview is, so it
 * keeps floating on top of whatever's in the foreground until this code
 * removes it -- which only happens once Rust's unlock formula
 * (OverlayState::unlocked) is actually satisfied. There is deliberately no
 * user-facing dismiss affordance anywhere in this class or in
 * native_overlay.html: unlike a notification, a raw WindowManager window has
 * no OS-level swipe-to-dismiss gesture at all, so non-dismissibility falls
 * out of the mechanism itself rather than needing extra flags to opt into.
 *
 * All public entry points hop onto the main thread themselves (WindowManager
 * and WebView both require it) so callers -- NativeBridgePlugin's command
 * handlers, which run off the main thread -- don't have to remember to. */
object NativeOverlayManager {
  private val mainHandler = Handler(Looper.getMainLooper())
  private var webView: WebView? = null
  private var windowManager: WindowManager? = null
  private var keyboardLayoutListener: ViewTreeObserver.OnGlobalLayoutListener? = null

  // Last-resort self-removal if this overlay is still showing this long
  // after it was created -- comfortably longer than the 5-minute nominal
  // break plus any reasonable OVERLAY_AUTO_CLOSE_MINUTES grace period, so it
  // should never fire under normal operation. It exists specifically for
  // the case initNativeOverlayChannel (native_overlay.rs::install_channel)
  // never actually completed -- overlayChannel stays null in
  // NativeBridgePlugin, every OverlayJsBridge method becomes a silent no-op
  // (channel?.sendObject just does nothing), and this WindowManager overlay
  // -- by design the one surface in this app with no user-facing dismiss
  // affordance at all -- would otherwise sit there forever with no way out
  // short of Force Stop. Deliberately does NOT go through the Rust channel
  // to trigger this: that channel being broken is exactly the failure mode
  // being guarded against, so routing the watchdog through it too would be
  // undermined by the same root cause. Rust's own OverlayState never learns
  // this happened (no reflection was submitted, so no check-in opens
  // either) -- same downstream behavior as every other force-close in this
  // app when nothing was actually submitted.
  private const val WATCHDOG_TIMEOUT_MS = 20 * 60 * 1000L

  // Call auto-hide (see startCallMonitoring). The overlay is a full-screen
  // window drawn above every Activity, including the dialer's incoming-call
  // screen, so without this a call arriving mid-break would leave the user
  // unable to reach Answer. While a call is ringing/active the overlay is
  // hidden and made untouchable; it comes back when the call ends. Rust's
  // OverlayState and schedule_auto_close are untouched and keep running: if
  // the break plus its grace period elapses during the call, Rust's own
  // close path calls hide() and there is simply nothing left to restore.
  private const val TAG = "NativeOverlayManager"

  // Only used below API 31, where AudioManager.OnModeChangedListener doesn't
  // exist. Tighter than lib.rs's 20s ANDROID_POLL_INTERVAL on purpose: a
  // ringtone lasts ~30s, so a 20s poll could leave the overlay covering the
  // call screen for most of the ring. One binder int read per tick, only
  // while the overlay is showing, on an uptime-based Handler (no wakelock).
  private const val CALL_POLL_INTERVAL_MS = 5_000L

  private var audioManager: AudioManager? = null

  // Typed Any? so this class never names an API 31 type in a field
  // signature on older devices.
  private var modeListener: Any? = null
  private var callPollRunnable: Runnable? = null
  private var hiddenForCall = false

  fun isShowing(): Boolean = webView != null

  // Ringtone/in-call covers cellular; in-communication covers VoIP
  // (WhatsApp/Meet/Zoom).
  private fun isCallMode(mode: Int): Boolean =
    mode == AudioManager.MODE_RINGTONE ||
      mode == AudioManager.MODE_IN_CALL ||
      mode == AudioManager.MODE_IN_COMMUNICATION

  /** Main thread only. Keeps the same WebView attached (so a half-typed
   * reflection and the breakit state survive) and just makes it invisible
   * and untouchable -- an invisible view alone would still leave the window
   * itself swallowing touches meant for the call UI. */
  private fun setHiddenForCall(hidden: Boolean) {
    val wv = webView ?: return
    val wm = windowManager ?: return
    if (hidden == hiddenForCall) return
    hiddenForCall = hidden
    try {
      val lp = wv.layoutParams as? WindowManager.LayoutParams ?: return
      val mask = WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
        WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE
      lp.flags = if (hidden) lp.flags or mask else lp.flags and mask.inv()
      wv.visibility = if (hidden) View.GONE else View.VISIBLE
      wm.updateViewLayout(wv, lp)
      Log.i(TAG, "call auto-hide: overlay ${if (hidden) "hidden" else "restored"}")
    } catch (e: Exception) {
      Log.w(TAG, "call auto-hide: updateViewLayout failed", e)
    }
  }

  private fun startCallMonitoring(context: Context) {
    try {
      val am = context.getSystemService(Context.AUDIO_SERVICE) as AudioManager
      audioManager = am
      // A break that opens mid-call starts hidden.
      setHiddenForCall(isCallMode(am.mode))
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
        val listener = AudioManager.OnModeChangedListener { mode ->
          setHiddenForCall(isCallMode(mode))
        }
        am.addOnModeChangedListener(context.mainExecutor, listener)
        modeListener = listener
        Log.i(TAG, "call monitoring: registered mode listener")
      } else {
        val poll = object : Runnable {
          override fun run() {
            if (webView == null) return
            setHiddenForCall(isCallMode(am.mode))
            mainHandler.postDelayed(this, CALL_POLL_INTERVAL_MS)
          }
        }
        callPollRunnable = poll
        mainHandler.postDelayed(poll, CALL_POLL_INTERVAL_MS)
        Log.i(TAG, "call monitoring: started ${CALL_POLL_INTERVAL_MS}ms poll")
      }
    } catch (e: Exception) {
      // Never let call monitoring take down the overlay itself.
      Log.w(TAG, "call monitoring: failed to start", e)
    }
  }

  private fun stopCallMonitoring() {
    try {
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
        (modeListener as? AudioManager.OnModeChangedListener)?.let {
          audioManager?.removeOnModeChangedListener(it)
        }
      }
    } catch (e: Exception) {
      Log.w(TAG, "call monitoring: failed to unregister", e)
    }
    callPollRunnable?.let { mainHandler.removeCallbacks(it) }
    modeListener = null
    callPollRunnable = null
    audioManager = null
    hiddenForCall = false
    Log.i(TAG, "call monitoring: stopped")
  }

  @SuppressLint("SetJavaScriptEnabled")
  fun show(context: Context, stateJson: String, channel: Channel?, hideOnCall: Boolean = true) {
    mainHandler.post {
      if (webView != null) {
        pushState(stateJson)
        return@post
      }

      val appContext = context.applicationContext
      val wm = appContext.getSystemService(Context.WINDOW_SERVICE) as WindowManager

      val wv = WebView(appContext)
      wv.settings.javaScriptEnabled = true
      wv.settings.domStorageEnabled = false
      // Explicit rather than relying on the platform default: file access
      // defaults to true through minSdk 29 (it only flipped to false at API
      // 30) and universal-access-from-file-URLs defaults false everywhere in
      // range -- this WebView only ever loads one bundled asset and has no
      // legitimate reason to read arbitrary files or grant file-origin pages
      // broadened access, so both are pinned rather than left to whichever
      // default happens to apply on a given device.
      wv.settings.allowFileAccess = false
      wv.settings.allowUniversalAccessFromFileURLs = false
      // See MainActivity.onWebViewCreate for why: keeps this WebView's own
      // dark styling (native_overlay.html) as the only source of truth
      // instead of layering the system's automatic darkening on top of it.
      if (WebViewFeature.isFeatureSupported(WebViewFeature.ALGORITHMIC_DARKENING)) {
        WebSettingsCompat.setAlgorithmicDarkeningAllowed(wv.settings, false)
      }
      wv.addJavascriptInterface(OverlayJsBridge(channel), "AndroidBridge")
      wv.webViewClient = object : WebViewClient() {
        override fun onPageFinished(view: WebView?, url: String?) {
          pushState(stateJson)
        }

        // Deny-all navigation: this overlay only ever loads the one bundled
        // asset URL below and never needs to follow a link or redirect
        // anywhere else. Without this, the JS bridge's own bug or a WebView
        // rendering quirk on an untrusted page could navigate this
        // TYPE_APPLICATION_OVERLAY window to arbitrary content instead of
        // just failing inertly.
        override fun shouldOverrideUrlLoading(view: WebView?, url: String?): Boolean = true
      }
      wv.loadUrl("file:///android_asset/native_overlay.html")

      // TYPE_APPLICATION_OVERLAY unconditionally: it's an API 26+ type, and
      // minSdk 29 is already past that floor -- no pre-26 fallback needed.
      //
      // No FLAG_NOT_FOCUSABLE / FLAG_NOT_TOUCH_MODAL: this overlay must be
      // able to receive touches (so the app underneath can't be interacted
      // with) and keyboard focus (so the reflection/breakit fields work),
      // unlike a click-through "chat heads"-style overlay.
      val params = WindowManager.LayoutParams(
        WindowManager.LayoutParams.MATCH_PARENT,
        WindowManager.LayoutParams.MATCH_PARENT,
        WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
        WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN,
        PixelFormat.TRANSLUCENT,
      )
      params.gravity = Gravity.TOP or Gravity.START
      params.softInputMode = WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE

      // Wrapped in try/catch: addView can throw (most concretely
      // WindowManager.BadTokenException, but also possible OEM-specific
      // rejections of a TYPE_APPLICATION_OVERLAY add even with the
      // permission granted) if the "display over other apps" permission is
      // revoked in the moment between triggerBreakScreen's own check and
      // this posted runnable actually running, or if the OEM blocks overlay
      // creation outright. Uncaught, that throw happens on the main thread
      // (this whole block runs inside mainHandler.post) and crashes the
      // entire app -- which would also take down the break notification
      // triggerBreakScreen already posted alongside this, since a dead
      // process can't do anything with a still-visible notification. Simply
      // not crashing is what actually lets that notification serve as the
      // real fallback it's meant to be.
      try {
        wm.addView(wv, params)
      } catch (e: Exception) {
        Log.w(TAG, "addView failed, break overlay not shown: $e")
        wv.destroy()
        return@post
      }
      Log.i(TAG, "break overlay shown")
      webView = wv
      windowManager = wm
      // Off by the Settings toggle: no listener/poll registered at all.
      if (hideOnCall) startCallMonitoring(appContext)

      // See WATCHDOG_TIMEOUT_MS's doc comment. Identity-checked against `wv`
      // when it fires so a callback scheduled for an overlay that already
      // closed normally -- and whose slot may since have been replaced by a
      // later break's own overlay -- can't tear down that unrelated
      // instance.
      mainHandler.postDelayed({
        if (webView === wv) {
          hide()
        }
      }, WATCHDOG_TIMEOUT_MS)

      // softInputMode's ADJUST_RESIZE/ADJUST_PAN only auto-applies to
      // "application" window types -- TYPE_APPLICATION_OVERLAY is a system
      // window type, so it never resizes/pans on its own when the IME shows.
      // A real device (API 29) confirmed this: native_overlay.html's
      // visualViewport-based spacer never grew beyond its static floor, and
      // the keyboard covered the focused field. getWindowVisibleDisplayFrame
      // () is the older, window-type-independent mechanism (the same one
      // keyboard-visibility libraries use for popups/overlays) -- it reports
      // the actual IME-adjusted visible frame for this window regardless, so
      // this measures the real keyboard height and feeds it to the page
      // directly.
      val listener = ViewTreeObserver.OnGlobalLayoutListener {
        val visibleFrame = Rect()
        wv.getWindowVisibleDisplayFrame(visibleFrame)
        val screenHeightPx = wv.resources.displayMetrics.heightPixels
        val keyboardPx = (screenHeightPx - visibleFrame.bottom).coerceAtLeast(0)
        val keyboardDp = keyboardPx / wv.resources.displayMetrics.density
        wv.evaluateJavascript("window.__setKeyboardInset && window.__setKeyboardInset($keyboardDp)", null)
      }
      wv.viewTreeObserver.addOnGlobalLayoutListener(listener)
      keyboardLayoutListener = listener
    }
  }

  fun update(stateJson: String) {
    mainHandler.post { pushState(stateJson) }
  }

  private fun pushState(stateJson: String) {
    val wv = webView ?: return
    // Encode as a JS string literal via a JSON string, not naive quote
    // escaping -- state text (a saved reflection draft, the breakit
    // challenge) can contain characters that would otherwise break out of a
    // hand-escaped '...' literal.
    val encoded = org.json.JSONObject.quote(stateJson)
    wv.evaluateJavascript("window.__updateOverlayState($encoded)", null)
  }

  fun hide() {
    mainHandler.post {
      val wv = webView ?: return@post
      val wm = windowManager ?: return@post
      keyboardLayoutListener?.let {
        if (wv.viewTreeObserver.isAlive) wv.viewTreeObserver.removeOnGlobalLayoutListener(it)
      }
      keyboardLayoutListener = null
      // removeView can throw IllegalArgumentException if the view was
      // already detached some other way (e.g. the window was torn down
      // out-of-band by the OS). Clearing `webView`/`windowManager` in a
      // `finally` -- not just after a successful removeView -- is what
      // matters here: an uncaught throw used to abort this function before
      // that reset ran, leaving `webView` non-null forever. isShowing()
      // would then permanently report true, every future hide() call would
      // keep hitting the same throwing removeView, every future
      // update()/pushState() would keep pushing state into a WebView no
      // longer attached to anything, and cancelBreakNotification would keep
      // re-launching MainActivity on every subsequent break -- effectively
      // bricking the native overlay for the rest of the process's life over
      // a single stale-view removal.
      try {
        wm.removeView(wv)
      } catch (e: Exception) {
        // Nothing else to do -- the view is presumably already gone from
        // the window manager's perspective, which is the state we want
        // `webView`/`windowManager` to reflect below regardless.
      } finally {
        stopCallMonitoring()
        wv.destroy()
        webView = null
        windowManager = null
      }
      // The main Activity's WebView was fully covered by this overlay for
      // the whole break -- on some devices (Honor/MediaTek confirmed) the
      // region it covered can be left showing a stale composited frame
      // (still black) until forced to redraw. See
      // MainActivity.forceRedrawMainWindow for detail.
      MainActivity.forceRedrawMainWindow()
    }
  }
}

/** Bridges native_overlay.html's JS back into Rust via the Channel Rust
 * registered once at startup (see native_overlay.rs::install_channel) --
 * this WebView has no Tauri IPC of its own, so this @JavascriptInterface is
 * the entire path back. Methods run on a WebView-internal thread, not the
 * main thread, matching how Channel.sendObject is meant to be called. */
class OverlayJsBridge(private val channel: Channel?) {
  @JavascriptInterface
  fun submitReflection(text: String) {
    channel?.sendObject(mapOf("kind" to "submit_reflection", "text" to text))
  }

  @JavascriptInterface
  fun breakitAttempt(input: String) {
    channel?.sendObject(mapOf("kind" to "breakit_attempt", "input" to input))
  }

  @JavascriptInterface
  fun saveTaskList(content: String) {
    channel?.sendObject(mapOf("kind" to "save_task_list", "content" to content))
  }

  @JavascriptInterface
  fun saveNotToDoList(content: String) {
    channel?.sendObject(mapOf("kind" to "save_not_to_do_list", "content" to content))
  }

  @JavascriptInterface
  fun syncWithDevice(deviceId: String) {
    channel?.sendObject(mapOf("kind" to "sync_with_device", "device_id" to deviceId))
  }

  @JavascriptInterface
  fun refreshPairedDevices() {
    channel?.sendObject(mapOf("kind" to "refresh_paired_devices"))
  }

  @JavascriptInterface
  fun devForceClose() {
    channel?.sendObject(mapOf("kind" to "dev_force_close"))
  }
}
