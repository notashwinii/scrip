package com.ashwini.scrip

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.OpenableColumns
import android.provider.Settings
import android.widget.Toast
import androidx.core.content.FileProvider
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File
import java.io.InputStream
import java.util.UUID
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.ThreadFactory
import java.util.concurrent.atomic.AtomicInteger

@InvokeArg
class UriArgs {
    lateinit var uri: String
}

@InvokeArg
class OpenStreamArgs {
    lateinit var uri: String
    lateinit var socketPath: String
    lateinit var tokenHex: String
}

@InvokeArg
class ToastArgs {
    lateinit var text: String
}

@InvokeArg
class ClipboardDirArgs {
    lateinit var dir: String
}

@InvokeArg
class WriteClipboardTextArgs {
    lateinit var text: String
}

@InvokeArg
class WriteClipboardImageArgs {
    lateinit var path: String
    lateinit var mime: String
}

@InvokeArg
class UrlArgs {
    lateinit var url: String
}

/**
 * Process-wide bounded inbox for shares arriving through `MainActivity` (`onCreate` and
 * `onNewIntent`). Surviving activity recreation and plugin registration timing ensures no share
 * is dropped between intents and Rust's `take_shares`.
 */
internal object ShareInbox {
    const val MAX_PENDING = 100
    const val MAX_SINGLE_TEXT_BYTES = 1024 * 1024
    const val MAX_PENDING_TEXT_BYTES = 4 * 1024 * 1024

    sealed class Shared {
        data class Text(val text: String, val byteLen: Int) : Shared()
        data class Stream(val uri: Uri) : Shared()
    }

    data class Batch(
        val items: List<Shared>,
        val dropped: Int,
        val oversizedTexts: Int,
    ) {
        val isEmpty: Boolean
            get() = items.isEmpty() && dropped == 0 && oversizedTexts == 0
    }

    private val lock = Any()
    private val pending = mutableListOf<Shared>()
    private var pendingTextBytes = 0
    private var dropped = 0
    private var oversizedTexts = 0

    fun receive(intent: Intent?, ownPackage: String) {
        try {
            if (intent == null) return
            // Reopened from recents: the share was already taken when it first arrived.
            if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return
            // A share always names its type (the intent filters match on it); one without is not a share.
            if (intent.type.isNullOrEmpty()) return

            val candidates = when (intent.action) {
                Intent.ACTION_SEND -> buildList {
                    textExtra(intent)?.let { add(Candidate.Text(it)) }
                    streamExtra(intent)?.let { add(Candidate.Stream(it)) }
                }
                Intent.ACTION_SEND_MULTIPLE -> buildList {
                    for (t in textsExtra(intent)) {
                        add(Candidate.Text(t))
                    }
                    for (u in streamsExtra(intent)) {
                        add(Candidate.Stream(u))
                    }
                }
                else -> emptyList()
            }
            if (candidates.isEmpty()) return

            var newOversized = 0
            val accepted = mutableListOf<Shared>()
            for (candidate in candidates) {
                when (candidate) {
                    is Candidate.Text -> {
                        if (candidate.text.isBlank()) continue
                        // UTF-8 byte length is always at least UTF-16 code unit length for valid Unicode.
                        if (candidate.text.length > MAX_SINGLE_TEXT_BYTES) {
                            newOversized += 1
                            continue
                        }
                        val bytes = candidate.text.toByteArray(Charsets.UTF_8).size
                        if (bytes > MAX_SINGLE_TEXT_BYTES) {
                            newOversized += 1
                            continue
                        }
                        accepted.add(Shared.Text(candidate.text, bytes))
                    }
                    is Candidate.Stream -> {
                        if (candidate.uri.scheme == "content" && !isOwn(candidate.uri, ownPackage)) {
                            accepted.add(Shared.Stream(candidate.uri))
                        }
                    }
                }
            }
            if (accepted.isEmpty() && newOversized == 0) return

            synchronized(lock) {
                oversizedTexts += newOversized
                for (item in accepted) {
                    if (pending.size >= MAX_PENDING) {
                        dropped += 1
                        continue
                    }
                    when (item) {
                        is Shared.Text -> {
                            if (pendingTextBytes + item.byteLen > MAX_PENDING_TEXT_BYTES) {
                                dropped += 1
                            } else {
                                pending.add(item)
                                pendingTextBytes += item.byteLen
                            }
                        }
                        is Shared.Stream -> pending.add(item)
                    }
                }
            }

            // Taken: the activity keeps this intent and must not hand the share over twice.
            intent.action = Intent.ACTION_MAIN
            intent.removeExtra(Intent.EXTRA_TEXT)
            intent.removeExtra(Intent.EXTRA_STREAM)
        } catch (_: Exception) {
            // Hostile or malformed binder extras must never crash activity launch/recreation.
        }
    }

    /**
     * Queues what the Quick Settings tile read, under the same limits and rules as a share: a
     * sensitive copy never reaches here ([ClipboardRead] refuses it before any content is read).
     */
    fun receiveClipboard(text: String?, image: Uri?) = synchronized(lock) {
        if (pending.size >= MAX_PENDING) {
            dropped += 1
            return
        }
        when {
            !text.isNullOrBlank() -> {
                val bytes = text.toByteArray(Charsets.UTF_8).size
                if (text.length > MAX_SINGLE_TEXT_BYTES || bytes > MAX_SINGLE_TEXT_BYTES) {
                    oversizedTexts += 1
                } else if (pendingTextBytes + bytes > MAX_PENDING_TEXT_BYTES) {
                    dropped += 1
                } else {
                    pending.add(Shared.Text(text, bytes))
                    pendingTextBytes += bytes
                }
            }
            image != null -> pending.add(Shared.Stream(image))
        }
    }

    fun drain(): Batch = synchronized(lock) {
        val batch = Batch(pending.toList(), dropped, oversizedTexts)
        pending.clear()
        pendingTextBytes = 0
        dropped = 0
        oversizedTexts = 0
        batch
    }

    /** Whether `uri` is served by one of this app's own providers (authority as Android reads it). */
    fun isOwn(uri: Uri, ownPackage: String): Boolean {
        val authority = uri.authority
            ?.substringAfterLast('@')
            ?.substringBefore(':')
            ?.lowercase()
            ?.trimEnd('.')
            ?: return false
        val own = ownPackage.lowercase()
        return authority == own || authority.startsWith("$own.")
    }

    /**
     * Strict external `content://` check matching Rust's `check_stream_uri`: only plain ASCII
     * provider characters (`[A-Za-z0-9._-]`) in the raw encoded authority (no `user@`, port, or
     * percent-escapes) and never belonging to this app.
     */
    fun isAllowedExternalContentUri(uri: Uri, ownPackage: String): Boolean {
        if (uri.scheme != "content") return false
        val raw = uri.encodedAuthority ?: return false
        if (raw.isEmpty()) return false
        for (ch in raw) {
            val ok = ch in 'a'..'z' ||
                ch in 'A'..'Z' ||
                ch in '0'..'9' ||
                ch == '.' ||
                ch == '_' ||
                ch == '-'
            if (!ok) return false
        }
        val authority = raw.lowercase().trimEnd('.')
        val own = ownPackage.lowercase()
        return authority != own && !authority.startsWith("$own.")
    }

    private sealed class Candidate {
        data class Text(val text: String) : Candidate()
        data class Stream(val uri: Uri) : Candidate()
    }

    private fun textExtra(intent: Intent): String? =
        intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()

    private fun textsExtra(intent: Intent): List<String> {
        val list = intent.getCharSequenceArrayListExtra(Intent.EXTRA_TEXT)
        if (list != null) {
            return (list as Iterable<*>).mapNotNull { (it as? CharSequence)?.toString() }
        }
        return listOfNotNull(textExtra(intent))
    }

    private fun streamExtra(intent: Intent): Uri? =
        if (Build.VERSION.SDK_INT >= 33) {
            intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.extras?.get(Intent.EXTRA_STREAM) as? Uri
        }

    private fun streamsExtra(intent: Intent): List<Uri> =
        if (Build.VERSION.SDK_INT >= 33) {
            intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
                ?.filterNotNull()
                ?: emptyList()
        } else {
            @Suppress("DEPRECATION")
            (intent.extras?.get(Intent.EXTRA_STREAM) as? Iterable<*>)
                ?.filterIsInstance<Uri>()
                ?: emptyList()
        }
}

/**
 * The Android half of Scrip's native side (the Rust half is `src/android.rs`).
 *
 * It drains shared items queued in `ShareInbox`, queries content providers on background worker
 * threads, streams approved `content://` URIs over single-use local Unix sockets on background
 * threads, opens web links, shows toasts, and reports the device's name.
 */
@TauriPlugin
class ScripNativePlugin(activity: Activity) : Plugin(activity) {
    private val appContext = activity.applicationContext
    private val mainHandler = Handler(Looper.getMainLooper())

    companion object {
        private const val DESCRIBE_BUDGET_MS = 5_000L
        private const val CHUNK_SIZE = 64 * 1024
        private const val MAX_STREAM_BYTES = 1024L * 1024L * 1024L

        /** Largest clipboard image handed over, as on the desktop and in Rust. */
        private const val MAX_CLIPBOARD_IMAGE_BYTES = 50L * 1024L * 1024L

        /** Cache directory holding the image the clipboard currently points at. */
        private const val CLIPBOARD_DIR = "clipboard"

        /** The label the system shows for a Scrip copy. */
        private const val CLIP_LABEL = "Scrip"


        private fun daemonFactory(prefix: String): ThreadFactory {
            val nextId = AtomicInteger(1)
            return ThreadFactory { runnable ->
                Thread(runnable, "$prefix-${nextId.getAndIncrement()}").apply {
                    isDaemon = true
                }
            }
        }

        private val shareDescribeExecutor: ExecutorService =
            Executors.newSingleThreadExecutor(daemonFactory("scrip-share-desc"))
        private val pickerDescribeExecutor: ExecutorService =
            Executors.newSingleThreadExecutor(daemonFactory("scrip-pick-desc"))
        private val openExecutor: ExecutorService =
            Executors.newFixedThreadPool(2, daemonFactory("scrip-stream-open"))
        private val pumpExecutor: ExecutorService =
            Executors.newFixedThreadPool(2, daemonFactory("scrip-stream-pump"))
        private val clipboardExecutor: ExecutorService =
            Executors.newSingleThreadExecutor(daemonFactory("scrip-clipboard"))
    }

    private fun minimalStreamEntry(uri: Uri): JSObject {
        val entry = JSObject()
        entry.put("kind", "stream")
        entry.put("uri", uri.toString())
        return entry
    }

    /** What the provider says about a content URI: display name, size and type, when known. */
    private fun describe(uri: Uri): JSObject {
        val entry = minimalStreamEntry(uri)
        // Only content URIs are queried; the Rust side refuses anything else anyway.
        if (uri.scheme != "content") return entry
        try {
            appContext.contentResolver.query(
                uri,
                arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val name = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (name >= 0 && !cursor.isNull(name)) entry.put("name", cursor.getString(name))
                    val size = cursor.getColumnIndex(OpenableColumns.SIZE)
                    if (size >= 0 && !cursor.isNull(size)) {
                        val reported = cursor.getLong(size)
                        if (reported >= 0L) entry.put("size", reported)
                    }
                }
            }
        } catch (_: Exception) {
            // Described by its URI alone.
        }
        try {
            appContext.contentResolver.getType(uri)?.let { entry.put("mime", it) }
        } catch (_: Exception) {
            // No type.
        }
        return entry
    }

    /** Everything shared since the last call, oldest first; each item is handed over once. */
    @Command
    fun takeShared(invoke: Invoke) {
        val batch = ShareInbox.drain()
        if (batch.isEmpty) {
            val empty = JSObject()
            empty.put("entries", JSArray())
            empty.put("dropped", 0)
            empty.put("oversizedTexts", 0)
            invoke.resolve(empty)
            return
        }
        shareDescribeExecutor.execute {
            val entries = JSArray()
            val deadline = SystemClock.elapsedRealtime() + DESCRIBE_BUDGET_MS
            for (item in batch.items) {
                when (item) {
                    is ShareInbox.Shared.Text -> {
                        val entry = JSObject()
                        entry.put("kind", "text")
                        entry.put("text", item.text)
                        entries.put(entry)
                    }
                    is ShareInbox.Shared.Stream -> {
                        val entry = if (SystemClock.elapsedRealtime() < deadline) {
                            describe(item.uri)
                        } else {
                            minimalStreamEntry(item.uri)
                        }
                        entries.put(entry)
                    }
                }
            }
            val result = JSObject()
            result.put("entries", entries)
            result.put("dropped", batch.dropped)
            result.put("oversizedTexts", batch.oversizedTexts)
            invoke.resolve(result)
        }
    }

    @Command
    fun describe(invoke: Invoke) {
        val args = invoke.parseArgs(UriArgs::class.java)
        val uri = Uri.parse(args.uri)
        pickerDescribeExecutor.execute {
            invoke.resolve(describe(uri))
        }
    }

    /**
     * Opens an external `content://` stream off the UI thread via `ContentResolver.openInputStream`
     * (honoring partial asset offsets/lengths), authenticates onto the single-use Unix socket, and
     * pumps length-framed chunks in the background.
     */
    @Command
    fun openStream(invoke: Invoke) {
        val args = invoke.parseArgs(OpenStreamArgs::class.java)
        val uri = Uri.parse(args.uri)
        if (!ShareInbox.isAllowedExternalContentUri(uri, appContext.packageName)) {
            invoke.reject("only shared content from another app can be opened")
            return
        }
        val token = decodeHex32(args.tokenHex)
        if (token == null) {
            invoke.reject("invalid stream token")
            return
        }
        val expectedDir = try {
            File(appContext.cacheDir, "streams").canonicalPath
        } catch (_: Exception) {
            invoke.reject("cannot verify stream socket directory")
            return
        }
        val socketFile = File(args.socketPath)
        val socketParent = try {
            socketFile.parentFile?.canonicalPath
        } catch (_: Exception) {
            null
        }
        if (socketParent != expectedDir || !socketFile.name.endsWith(".sock")) {
            invoke.reject("unexpected stream socket path")
            return
        }

        openExecutor.execute {
            var input: InputStream? = null
            var socket: LocalSocket? = null
            try {
                val opened = appContext.contentResolver.openInputStream(uri)
                    ?: throw IllegalStateException("provider returned no stream")
                input = opened
                val sock = LocalSocket()
                socket = sock
                sock.connect(
                    LocalSocketAddress(args.socketPath, LocalSocketAddress.Namespace.FILESYSTEM)
                )
                val out = sock.outputStream
                out.write(token)
                out.flush()
                invoke.resolve()
                input = null
                socket = null
                pumpExecutor.execute {
                    pumpStream(opened, sock)
                }
            } catch (e: Exception) {
                try {
                    input?.close()
                } catch (_: Exception) {
                }
                try {
                    socket?.close()
                } catch (_: Exception) {
                }
                invoke.reject(e.message ?: "could not open shared content")
            }
        }
    }

    private fun pumpStream(input: InputStream, socket: LocalSocket) {
        val buf = ByteArray(CHUNK_SIZE)
        val header = ByteArray(4)
        var total = 0L
        try {
            val out = socket.outputStream
            while (true) {
                val read = input.read(buf)
                if (read < 0) {
                    header[0] = 0
                    header[1] = 0
                    header[2] = 0
                    header[3] = 0
                    out.write(header)
                    out.flush()
                    break
                }
                if (read == 0) continue
                total += read
                header[0] = ((read ushr 24) and 0xFF).toByte()
                header[1] = ((read ushr 16) and 0xFF).toByte()
                header[2] = ((read ushr 8) and 0xFF).toByte()
                header[3] = (read and 0xFF).toByte()
                out.write(header)
                out.write(buf, 0, read)
                if (total > MAX_STREAM_BYTES) {
                    // Stop right after crossing 1 GiB without sending 0u32 so Rust aborts cleanly.
                    out.flush()
                    break
                }
            }
        } catch (_: Exception) {
            try {
                header[0] = 0xFF.toByte()
                header[1] = 0xFF.toByte()
                header[2] = 0xFF.toByte()
                header[3] = 0xFF.toByte()
                socket.outputStream.write(header)
                socket.outputStream.flush()
            } catch (_: Exception) {
            }
        } finally {
            try {
                input.close()
            } catch (_: Exception) {
            }
            try {
                socket.close()
            } catch (_: Exception) {
            }
        }
    }

    private fun decodeHex32(hex: String): ByteArray? {
        if (hex.length != 64) return null
        val out = ByteArray(32)
        for (i in 0 until 32) {
            val hi = Character.digit(hex[i * 2], 16)
            val lo = Character.digit(hex[i * 2 + 1], 16)
            if (hi < 0 || lo < 0) return null
            out[i] = ((hi shl 4) or lo).toByte()
        }
        return out
    }

    /**
     * What the clipboard holds, unless it is sensitive: text, an image written into `dir` as a
     * file (the bytes never travel through the bridge), or nothing. The description is checked
     * first, so a sensitive copy is refused without reading it.
     */
    @Command
    fun readClipboard(invoke: Invoke) {
        val args = invoke.parseArgs(ClipboardDirArgs::class.java)
        mainHandler.post {
            when (val outcome = ClipboardRead.read(appContext)) {
                is ClipboardRead.Outcome.Text -> {
                    val reply = JSObject()
                    reply.put("kind", "text")
                    reply.put("text", outcome.text)
                    invoke.resolve(reply)
                }
                is ClipboardRead.Outcome.Image -> readClipboardImage(invoke, outcome, args.dir)
                ClipboardRead.Outcome.Sensitive,
                ClipboardRead.Outcome.Empty -> invoke.resolve(emptyClipboard())
            }
        }
    }

    /** The empty reply: the clipboard holds nothing Scrip may read. */
    private fun emptyClipboard(): JSObject {
        val reply = JSObject()
        reply.put("kind", "empty")
        return reply
    }

    /**
     * Opens the image's stream at once (the clipboard grant is only for the current clip) and
     * copies it into the directory Rust named, on a worker thread. The file's name is its
     * extension for the type and a random id; Rust checks the rest.
     */
    private fun readClipboardImage(
        invoke: Invoke,
        image: ClipboardRead.Outcome.Image,
        dir: String,
    ) {
        val stream = try {
            appContext.contentResolver.openInputStream(image.uri)
        } catch (_: SecurityException) {
            null
        } catch (_: Exception) {
            null
        }
        if (stream == null) {
            invoke.resolve(emptyClipboard())
            return
        }
        clipboardExecutor.execute {
            var file: File? = null
            try {
                val target = File(dir)
                if (!target.exists() && !target.mkdirs()) {
                    throw IllegalStateException("the clipboard directory cannot be created")
                }
                val candidate = File(
                    target,
                    UUID.randomUUID().toString().replace("-", "") +
                        "." + ClipboardRead.extensionFor(image.mime),
                )
                file = candidate
                var total = 0L
                stream.use { input ->
                    candidate.outputStream().use { out ->
                        val buffer = ByteArray(CHUNK_SIZE)
                        while (true) {
                            val read = input.read(buffer)
                            if (read < 0) break
                            total += read
                            if (total > MAX_CLIPBOARD_IMAGE_BYTES) {
                                throw IllegalStateException(
                                    "the clipboard image is larger than 50 MiB",
                                )
                            }
                            out.write(buffer, 0, read)
                        }
                    }
                }
                if (total == 0L) throw IllegalStateException("the clipboard image is empty")
                if (candidate.parentFile?.canonicalPath != target.canonicalPath) {
                    throw IllegalStateException("the clipboard image was written in the wrong place")
                }
                val reply = JSObject()
                reply.put("kind", "image")
                reply.put("mime", image.mime)
                reply.put("path", candidate.absolutePath)
                reply.put("size", total)
                invoke.resolve(reply)
            } catch (e: Exception) {
                file?.delete()
                invoke.reject(e.message ?: "the clipboard image cannot be read")
            }
        }
    }

    /**
     * Puts text on the clipboard through the app's own `ClipData`, marked sensitive as Android
     * requires of every app that writes the clipboard.
     */
    @Command
    fun writeClipboardText(invoke: Invoke) {
        val args = invoke.parseArgs(WriteClipboardTextArgs::class.java)
        mainHandler.post {
            try {
                val manager = appContext.getSystemService(ClipboardManager::class.java)
                    ?: throw IllegalStateException("the clipboard is not available")
                val clip = ClipData.newPlainText(CLIP_LABEL, args.text)
                ClipboardRead.markSensitive(clip)
                manager.setPrimaryClip(clip)
                invoke.resolve()
            } catch (e: Exception) {
                invoke.reject(e.message ?: "the clipboard cannot be written")
            }
        }
    }

    /**
     * Puts image bytes written by Rust on the clipboard: a `content://` URI from the clipboard
     * FileProvider (cache `clipboard/` only) and a `ClipData` marked sensitive. The previous
     * image file, if any, is removed before the new one is written on the Rust side.
     */
    @Command
    fun writeClipboardImage(invoke: Invoke) {
        val args = invoke.parseArgs(WriteClipboardImageArgs::class.java)
        val file = File(args.path)
        val dir = File(appContext.cacheDir, CLIPBOARD_DIR)
        val inside = try {
            file.parentFile?.canonicalPath == dir.canonicalPath
        } catch (_: Exception) {
            false
        }
        if (!inside || !file.isFile) {
            invoke.reject("only a clipboard image Scrip wrote can be copied")
            return
        }
        if (!args.mime.startsWith("image/") ||
            file.length() <= 0L ||
            file.length() > MAX_CLIPBOARD_IMAGE_BYTES
        ) {
            invoke.reject("the image is empty or larger than 50 MiB")
            return
        }
        mainHandler.post {
            try {
                val manager = appContext.getSystemService(ClipboardManager::class.java)
                    ?: throw IllegalStateException("the clipboard is not available")
                val uri = FileProvider.getUriForFile(
                    appContext,
                    "${appContext.packageName}.fileprovider",
                    file,
                )
                val clip = ClipData.newUri(appContext.contentResolver, CLIP_LABEL, uri)
                ClipboardRead.markSensitive(clip)
                manager.setPrimaryClip(clip)
                invoke.resolve()
            } catch (e: Exception) {
                invoke.reject(e.message ?: "the clipboard cannot be written")
            }
        }
    }

    @Command
    fun toast(invoke: Invoke) {
        val args = invoke.parseArgs(ToastArgs::class.java)
        mainHandler.post {
            Toast.makeText(appContext, args.text, Toast.LENGTH_SHORT).show()
        }
        invoke.resolve()
    }

    /** Opens a web link in the browser. The Rust side lets only http(s) links through. */
    @Command
    fun openUrl(invoke: Invoke) {
        val args = invoke.parseArgs(UrlArgs::class.java)
        val uri = Uri.parse(args.url)
        if (uri.scheme != "http" && uri.scheme != "https") {
            invoke.reject("only http and https links open")
            return
        }
        try {
            val intent = Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE)
            val current = MainActivity.currentActivity()
            if (current != null) {
                current.startActivity(intent)
            } else {
                appContext.startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
            }
            invoke.resolve()
        } catch (_: Exception) {
            invoke.reject("no app can open this link")
        }
    }

    /** The name the person gave the phone (Settings > About), and its maker and model. */
    @Command
    fun deviceName(invoke: Invoke) {
        val result = JSObject()
        try {
            Settings.Global.getString(appContext.contentResolver, Settings.Global.DEVICE_NAME)
                ?.let { result.put("name", it) }
        } catch (_: Exception) {
            // Maker and model will do.
        }
        result.put("manufacturer", Build.MANUFACTURER)
        result.put("model", Build.MODEL)
        invoke.resolve(result)
    }
}
