package com.ashwini.scrip

import android.os.Bundle
import android.view.View
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  companion object {
    /**
     * The activity was re-created from saved state (e.g. after Android ended the process in
     * the background): its intent is the one it was first started with, already handled then.
     */
    @Volatile
    var restored = false
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    restored = savedInstanceState != null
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
}
