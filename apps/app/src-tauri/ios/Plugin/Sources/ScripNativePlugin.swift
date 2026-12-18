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
  /// What the clipboard holds: text, an image written into `dir`, or nothing. A clipboard with
  /// neither strings nor images is not read at all.
  @objc public func readClipboard(_ invoke: Invoke) throws {
    let args = try invoke.parseArgs(ReadClipboardArgs.self)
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
      guard pasteboard.hasImages,
        let image = pasteboard.image,
        let data = image.pngData(),
        data.count > 0,
        data.count <= ClipboardImage.maxBytes
      else {
        let reply: JsonObject = ["kind": "empty"]
        invoke.resolve(reply)
        return
      }
      guard let cache = ClipboardImage.cacheDirectory() else {
        invoke.reject("the app's cache is not available")
        return
      }
      let directory = URL(fileURLWithPath: args.dir, isDirectory: true).standardizedFileURL
      guard directory.path.hasPrefix(cache.standardizedFileURL.path + "/") else {
        invoke.reject("the clipboard image was asked for outside the app's cache")
        return
      }
      let file = directory.appendingPathComponent(
        "\(ClipboardImage.newId()).png", isDirectory: false)
      do {
        try FileManager.default.createDirectory(
          at: directory, withIntermediateDirectories: true)
        try data.write(to: file, options: [.atomic])
      } catch {
        invoke.reject("the clipboard image cannot be saved: \(error.localizedDescription)")
        return
      }
      let reply: JsonObject = [
        "kind": "image",
        "mime": "image/png",
        "path": file.path,
        "size": data.count,
      ]
      invoke.resolve(reply)
    }
  }

  /// Puts text on the clipboard as local-only, so it stays on this phone. The type is the plain
  /// text UTI as a string: `UTType` needs iOS 14, and this plugin also builds for iOS 13 (the
  /// app itself runs on iOS 15 and later).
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
    // `UTType` needs iOS 14; the plugin itself also builds for iOS 13.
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
