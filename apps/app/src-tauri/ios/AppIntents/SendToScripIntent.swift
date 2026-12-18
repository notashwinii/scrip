// "Send to Scrip": a Shortcuts action that puts text or a file into Scrip's feed.
//
// A Shortcut can be bound to Settings › Accessibility › Touch › Back Tap › Double Tap, which is
// the quickest way to get what is on the clipboard into Scrip on an iPhone: the Shortcut's
// "Get Clipboard" action reads the clipboard (as the person's own automation), and this intent
// receives it as a parameter. The intent never reads `UIPasteboard` itself: that would show the
// system's paste prompt (and, without permission, return nothing).
//
// The intent runs in the app and returns at once: it writes a small manifest (and the file, if
// there is one) into the app's outbox and opens Scrip. The Rust side drains the outbox when the
// app starts or comes to the foreground, asks once in a system dialog, and adds what the person
// approves. Nothing is added without that confirmation, exactly as for a document opened in
// Scrip.

import AppIntents
import Foundation
import UniformTypeIdentifiers

@available(iOS 16.0, *)
enum Outbox {
  static let readyNotification = Notification.Name("com.ashwini.scrip.outboxReady")

  /// The outbox directory: Application Support/<bundle id>/outbox. Its parent is the app's data
  /// directory, which the Rust side reads (`src/ios.rs`).
  static func directory() throws -> URL {
    guard
      let support = FileManager.default.urls(
        for: .applicationSupportDirectory, in: .userDomainMask
      ).first
    else {
      throw OutboxError.noApplicationSupport
    }
    let bundle = Bundle.main.bundleIdentifier ?? "com.ashwini.scrip"
    return support
      .appendingPathComponent(bundle, isDirectory: true)
      .appendingPathComponent("outbox", isDirectory: true)
  }

  /// A random id for one entry; the manifest and its payload share it.
  static func newId() -> String {
    UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
  }

  static func write(text: String?, file: IntentFile?) throws {
    let trimmedText: String?
    if let text, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
      guard text.utf8.count <= maxTextBytes else {
        throw OutboxError.textTooLarge
      }
      trimmedText = text
    } else {
      trimmedText = nil
    }
    if trimmedText == nil && file == nil {
      throw OutboxError.nothing
    }
    var textManifest: URL?
    if let validText = trimmedText {
      textManifest = try writeManifest(["kind": "text", "text": validText], id: newId())
    }
    if let file {
      do {
        try writeFileEntry(file)
      } catch {
        if let written = textManifest {
          try? FileManager.default.removeItem(at: written)
        }
        throw error
      }
    }
  }

  private static func writeFileEntry(_ file: IntentFile) throws {
    let directory = try directory()
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let id = newId()
    let payload = directory.appendingPathComponent("\(id).bin", isDirectory: false)
    do {
      if let url = file.fileURL {
        let accessing = url.startAccessingSecurityScopedResource()
        defer {
          if accessing { url.stopAccessingSecurityScopedResource() }
        }
        let size = try FileManager.default.attributesOfItem(atPath: url.path)[.size] as? NSNumber
        guard let size, size.intValue > 0, size.intValue <= maxFileBytes else {
          throw OutboxError.fileTooLarge
        }
        try FileManager.default.copyItem(at: url, to: payload)
      } else {
        let data = file.data
        guard !data.isEmpty, data.count <= maxFileBytes else {
          throw OutboxError.fileTooLarge
        }
        try data.write(to: payload, options: [.atomic])
      }
      var manifest: [String: Any] = [
        "kind": "file",
        "name": String(file.filename.prefix(255)),
        "file": payload.lastPathComponent,
      ]
      if let mime = file.type?.preferredMIMEType {
        manifest["mime"] = mime
      }
      try writeManifest(manifest, id: id)
    } catch {
      try? FileManager.default.removeItem(at: payload)
      throw error
    }
  }

  @discardableResult
  private static func writeManifest(_ manifest: [String: Any], id: String) throws -> URL {
    let directory = try directory()
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let data = try JSONSerialization.data(withJSONObject: manifest, options: [])
    let target = directory.appendingPathComponent("\(id).json", isDirectory: false)
    try data.write(to: target, options: [.atomic])
    return target
  }

  /// The most a shortcut may leave in the outbox; the same limit a shared file has.
  static let maxFileBytes = 1024 * 1024 * 1024
  /// Longest text a shortcut may send; the same limit a shared text has.
  static let maxTextBytes = 1024 * 1024

  enum OutboxError: LocalizedError {
    case noApplicationSupport
    case fileTooLarge
    case textTooLarge
    case nothing

    var errorDescription: String? {
      switch self {
      case .noApplicationSupport:
        return "Scrip has no Application Support directory."
      case .fileTooLarge:
        return "The file is empty or larger than 1 GiB."
      case .textTooLarge:
        return "The text is longer than 1 MiB."
      case .nothing:
        return "There is no text or file to send."
      }
    }
  }
}

@available(iOS 16.0, *)
struct SendToScripIntent: AppIntent {
  static var title: LocalizedStringResource = "Send to Scrip"
  static var description: IntentDescription? = IntentDescription(
    "Put text or a file into your Scrip feed. Scrip opens and asks before saving it.")

  /// On iOS 16–25 this opens the app, while `perform()` also posts `Outbox.readyNotification` so
  /// an already-foregrounded or early-resumed app drains the outbox once `perform()` finishes.
  /// On iOS 26+, `.foreground(.deferred)` runs `perform()` in the background first and brings the
  /// app forward only if it succeeds.
  static var openAppWhenRun: Bool = true

  #if compiler(>=6.2)
    @available(iOS 26.0, *)
    static var supportedModes: IntentModes { .foreground(.deferred) }
  #endif

  @Parameter(title: "Text")
  var text: String?

  @Parameter(title: "File")
  var file: IntentFile?

  func perform() async throws -> some IntentResult {
    try Outbox.write(text: text, file: file)
    NotificationCenter.default.post(name: Outbox.readyNotification, object: nil)
    return .result()
  }
}

@available(iOS 16.0, *)
struct ScripShortcuts: AppShortcutsProvider {
  static var appShortcuts: [AppShortcut] {
    AppShortcut(
      intent: SendToScripIntent(),
      phrases: [
        "Send to \(.applicationName)",
        "Add to \(.applicationName)",
      ],
      shortTitle: "Send to Scrip",
      systemImageName: "square.and.arrow.down"
    )
  }
}
