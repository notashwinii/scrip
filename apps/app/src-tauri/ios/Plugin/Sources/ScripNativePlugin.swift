// The iOS half of Scrip's native side (the Rust half is `src/ios.rs`).
//
// The clipboard is read and written here rather than through a generic clipboard API, because
// iOS has rules only this side can honour:
//
//   - `hasStrings` / `hasImages` answer without reading anything, so an empty clipboard costs no
//     system paste notification. Only what the person opted into reading is touched, and only
//     while Scrip is in the foreground (the Rust side reads once per foreground).
//   - Every write is `.localOnly`, so what Scrip copies does not follow the person to another
//     device through Universal Clipboard.
//   - An image is handed over as a file in the app's cache (a 50 MiB screenshot does not belong
//     in a bridge string); the Rust side checks the path, the type and the size.

import Tauri
import UIKit
import UniformTypeIdentifiers

struct ReadClipboardArgs: Decodable {
  let dir: String
}

struct WriteTextArgs: Decodable {
  let text: String
}

struct WriteImageArgs: Decodable {
  let path: String
  let mime: String
}

enum ClipboardImage {
  /// Largest image read from or written to the clipboard, as on the desktop and in Rust.
  static let maxBytes = 50 * 1024 * 1024
  /// Longest clipboard text handed over; longer text is not a clip.
  static let maxTextBytes = 1024 * 1024

  /// Raw pasteboard UTIs checked in metadata-only order before falling back to `UIImage.pngData`,
  /// so an image already encoded on the clipboard keeps its original bytes and extension.
  static let rawImageTypes: [(uti: String, mime: String)] = [
    ("public.png", "image/png"),
    ("public.jpeg", "image/jpeg"),
    ("public.heic", "image/heic"),
    ("com.compuserve.gif", "image/gif"),
    ("org.webmproject.webp", "image/webp"),
    ("public.avif", "image/avif"),
    ("public.svg-image", "image/svg+xml"),
    ("public.tiff", "image/tiff"),
    ("com.microsoft.bmp", "image/bmp"),
  ]

  /// The extension matching a MIME type; it must match `image_extension` in Rust.
  static func extensionFor(_ mime: String) -> String {
    let essence = mime.split(separator: ";").first.map(String.init)?
      .trimmingCharacters(in: .whitespaces).lowercased() ?? mime.lowercased()
    switch essence {
    case "image/png": return "png"
    case "image/jpeg": return "jpg"
    case "image/gif": return "gif"
    case "image/webp": return "webp"
    case "image/avif": return "avif"
    case "image/heic": return "heic"
    case "image/svg+xml": return "svg"
    case "image/bmp": return "bmp"
    case "image/tiff": return "tiff"
    default: return "img"
    }
  }

  /// The app's cache directory, the only place clipboard files may go.
  static func cacheDirectory() -> URL? {
    FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
  }

  /// A fresh 32-digit lowercase hex id for one hand-over file.
  static func newId() -> String {
    UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
  }
}

@objc public class ScripNativePlugin: Plugin {
  private static let outboxReadyNotification = Notification.Name("com.ashwini.scrip.outboxReady")
  private let outboxLock = NSLock()
  private var outboxReady = false
  private var outboxWaiter: Invoke?

  public override init() {
    super.init()
    NotificationCenter.default.addObserver(
      self,
      selector: #selector(handleOutboxReady),
      name: ScripNativePlugin.outboxReadyNotification,
      object: nil
    )
  }

  deinit {
    NotificationCenter.default.removeObserver(self)
  }

  @objc private func handleOutboxReady() {
    signalOutboxReady()
  }

  private func signalOutboxReady() {
    outboxLock.lock()
    let waiter = outboxWaiter
    if waiter != nil {
      outboxWaiter = nil
    } else {
      outboxReady = true
    }
    outboxLock.unlock()
    waiter?.resolve()
  }

  /// Resolves when `SendToScripIntent` writes an entry to the outbox, or immediately if one
  /// already arrived before the watcher started waiting.
  @objc public func waitForOutbox(_ invoke: Invoke) throws {
    outboxLock.lock()
    if outboxReady {
      outboxReady = false
      outboxLock.unlock()
      invoke.resolve()
      return
    }
    let previous = outboxWaiter
    outboxWaiter = invoke
    outboxLock.unlock()
    previous?.reject("replaced by a newer outbox waiter")
  }

  /// What the clipboard holds: text, an image written into `dir`, or nothing. A clipboard with
  /// neither strings nor images is not read at all, and an image triggers at most one pasteboard
  /// read before moving encoding and disk I/O off the main queue.
  @objc public func readClipboard(_ invoke: Invoke) throws {
    let args = try invoke.parseArgs(ReadClipboardArgs.self)
    guard let cache = ClipboardImage.cacheDirectory() else {
      invoke.reject("the app's cache is not available")
      return
    }
    let directory = URL(fileURLWithPath: args.dir, isDirectory: true).standardizedFileURL
    guard directory.path.hasPrefix(cache.standardizedFileURL.path + "/") else {
      invoke.reject("the clipboard image was asked for outside the app's cache")
      return
    }
    DispatchQueue.main.async {
      let pasteboard = UIPasteboard.general
      if pasteboard.hasStrings {
        let text = pasteboard.string ?? ""
        if !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
          guard text.utf8.count <= ClipboardImage.maxTextBytes else {
            let reply: JsonObject = ["kind": "empty"]
            invoke.resolve(reply)
            return
          }
          let reply: JsonObject = ["kind": "text", "text": text]
          invoke.resolve(reply)
          return
        }
      }
      guard pasteboard.hasImages else {
        let reply: JsonObject = ["kind": "empty"]
        invoke.resolve(reply)
        return
      }
      var rawData: Data?
      var rawMime: String?
      var attemptedRead = false
      for candidate in ClipboardImage.rawImageTypes {
        if pasteboard.contains(pasteboardTypes: [candidate.uti]) {
          attemptedRead = true
          rawData = pasteboard.data(forPasteboardType: candidate.uti)
          rawMime = candidate.mime
          break
        }
      }
      let fallbackImage: UIImage? = attemptedRead ? nil : pasteboard.image
      DispatchQueue.global(qos: .userInitiated).async {
        let encoded: Data?
        let mime: String
        if let data = rawData, let matchedMime = rawMime {
          encoded = data
          mime = matchedMime
        } else if let image = fallbackImage {
          encoded = image.pngData()
          mime = "image/png"
        } else {
          encoded = nil
          mime = "image/png"
        }
        guard let data = encoded,
          data.count > 0,
          data.count <= ClipboardImage.maxBytes
        else {
          let reply: JsonObject = ["kind": "empty"]
          invoke.resolve(reply)
          return
        }
        let ext = ClipboardImage.extensionFor(mime)
        let file = directory.appendingPathComponent(
          "\(ClipboardImage.newId()).\(ext)", isDirectory: false)
        do {
          try FileManager.default.createDirectory(
            at: directory, withIntermediateDirectories: true)
          try data.write(to: file, options: [.atomic])
        } catch {
          try? FileManager.default.removeItem(at: file)
          invoke.reject("the clipboard image cannot be saved: \(error.localizedDescription)")
          return
        }
        let reply: JsonObject = [
          "kind": "image",
          "mime": mime,
          "path": file.path,
          "size": data.count,
        ]
        invoke.resolve(reply)
      }
    }
  }

  /// Puts text on the clipboard as local-only, so it stays on this phone. Uses the plain-text UTI
  /// string because `tauri-utils` / `swift-rs` defaults `IPHONEOS_DEPLOYMENT_TARGET` to 13.0 when
  /// unset (e.g. standalone `cargo clippy`), overriding `Package.swift`'s `.iOS("15.0")`.
  @objc public func writeClipboardText(_ invoke: Invoke) throws {
    let args = try invoke.parseArgs(WriteTextArgs.self)
    DispatchQueue.main.async {
      UIPasteboard.general.setItems(
        [["public.utf8-plain-text": args.text]],
        options: [.localOnly: true]
      )
      invoke.resolve()
    }
  }

  /// Puts an image file Rust wrote in the cache on the clipboard, local-only.
  @objc public func writeClipboardImage(_ invoke: Invoke) throws {
    let args = try invoke.parseArgs(WriteImageArgs.self)
    guard args.mime.lowercased().hasPrefix("image/") else {
      invoke.reject("only an image can be copied as an image")
      return
    }
    guard let cache = ClipboardImage.cacheDirectory() else {
      invoke.reject("the app's cache is not available")
      return
    }
    let file = URL(fileURLWithPath: args.path).standardizedFileURL
    guard file.path.hasPrefix(cache.standardizedFileURL.path + "/") else {
      invoke.reject("only an image in the app's cache can be copied")
      return
    }
    let size: Int
    do {
      let attributes = try FileManager.default.attributesOfItem(atPath: file.path)
      size = (attributes[.size] as? NSNumber)?.intValue ?? 0
    } catch {
      invoke.reject("the image cannot be read: \(error.localizedDescription)")
      return
    }
    guard size > 0, size <= ClipboardImage.maxBytes else {
      invoke.reject("the image is empty or larger than 50 MiB")
      return
    }
    // `UTType` needs iOS 14; `tauri-utils` / `swift-rs` defaults `IPHONEOS_DEPLOYMENT_TARGET` to
    // 13.0 when unset, overriding `Package.swift`'s `.iOS("15.0")`.
    guard #available(iOS 14.0, *) else {
      invoke.reject("copying an image needs iOS 14 or later")
      return
    }
    guard let type = UTType(mimeType: args.mime.split(separator: ";").first.map(String.init)?
      .trimmingCharacters(in: .whitespaces) ?? args.mime)
    else {
      invoke.reject("the image type is not known")
      return
    }
    let data: Data
    do {
      data = try Data(contentsOf: file, options: [.mappedIfSafe])
    } catch {
      invoke.reject("the image cannot be read: \(error.localizedDescription)")
      return
    }
    DispatchQueue.main.async {
      UIPasteboard.general.setItems(
        [[type.identifier: data]],
        options: [.localOnly: true]
      )
      invoke.resolve()
    }
  }
}

@_cdecl("init_plugin_scrip_native")
public func initPluginScripNative() -> Plugin {
  return ScripNativePlugin()
}
