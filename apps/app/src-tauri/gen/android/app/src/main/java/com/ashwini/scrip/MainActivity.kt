package com.ashwini.scrip

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.view.View
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import java.lang.ref.WeakReference

class MainActivity : TauriActivity() {
  companion object {
    @Volatile
    private var activeRef: WeakReference<Activity>? = null

    /** The live foreground/created activity, if any (never a finishing or destroyed instance). */
    fun currentActivity(): Activity? {
      val current = activeRef?.get() ?: return null
      return if (!current.isFinishing && !current.isDestroyed) current else null
    }
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    activeRef = WeakReference(this)
    // A share that started the activity lands directly in the process-wide inbox; when Android
    // recreates the activity from saved state (e.g. after background process death), its launch
    // intent was already handled earlier and must not be re-queued.
    if (savedInstanceState == null) {
      ShareInbox.receive(intent, applicationContext.packageName)
    }
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    // Drawing edge to edge, the web view would sit under the status bar, the navigation bar,
    // a display cutout and the keyboard. Pad the content by those insets instead, so the page
    // always gets exactly the visible area: older WebViews report no CSS safe-area insets, and
    // none report the keyboard.
    val content = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      val visible = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or
          WindowInsetsCompat.Type.displayCutout() or
          WindowInsetsCompat.Type.ime()
      )
      view.setPadding(visible.left, visible.top, visible.right, visible.bottom)
      WindowInsetsCompat.CONSUMED
    }
  }

  override fun onResume() {
    super.onResume()
    activeRef = WeakReference(this)
  }

  override fun onNewIntent(intent: Intent) {
    // Queue before super so shares arriving before plugin registration are never lost.
    ShareInbox.receive(intent, applicationContext.packageName)
    super.onNewIntent(intent)
  }

  override fun onDestroy() {
    if (activeRef?.get() === this) {
      activeRef = null
    }
    super.onDestroy()
  }
}
