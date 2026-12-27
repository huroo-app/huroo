import AppKit
import HurooCore
import QuickLookThumbnailing
import UniformTypeIdentifiers

/// System icons first, then a Quick Look thumbnail in icon mode once it is ready.
final class Icons {
  static let shared = Icons()

  /// One generic icon per extension for plain files; per path for folders,
  /// packages and links, which may have their own.
  private var generic: [String: NSImage] = [:]
  private var specific: [String: NSImage] = [:]
  private let thumbnails = NSCache<NSString, NSImage>()
  private var pending: Set<String> = []
  private static let size: CGFloat = 18

  func icon(for row: Row, thumbnailReady: @escaping @MainActor (NSImage) -> Void) -> NSImage {
    if let thumbnail = thumbnails.object(forKey: row.path as NSString) { return thumbnail }
    if row.kind != .file {
      if let icon = specific[row.path] { return icon }
      let icon = Self.icon(forPath: row.path)
      specific[row.path] = icon
      return icon
    }
    requestThumbnail(row.path, ready: thumbnailReady)
    let ext = (row.name as NSString).pathExtension.lowercased()
    if let icon = generic[ext] { return icon }
    let icon = NSWorkspace.shared.icon(for: UTType(filenameExtension: ext) ?? .data)
    generic[ext] = icon
    return icon
  }

  /// A folder's own icon, or a file's by its type, without a thumbnail.
  func icon(path: String, isFolder: Bool) -> NSImage {
    if isFolder || (path as NSString).pathExtension.isEmpty {
      if let icon = specific[path] { return icon }
      let icon = Self.icon(forPath: path)
      specific[path] = icon
      return icon
    }
    let ext = (path as NSString).pathExtension.lowercased()
    if let icon = generic[ext] { return icon }
    let icon = NSWorkspace.shared.icon(for: UTType(filenameExtension: ext) ?? .data)
    generic[ext] = icon
    return icon
  }

  /// NSWorkspace's icon for `path`, except for the home folders whose icon lookup reads a media
  /// library, which makes macOS ask for access to Apple Music: their system icon instead.
  static func icon(forPath path: String) -> NSImage {
    let resolved = (path as NSString).resolvingSymlinksInPath
    if let name = mediaFolderIcons[resolved],
      let icon = NSImage(
        contentsOfFile: "/System/Library/CoreServices/CoreTypes.bundle/Contents/Resources/\(name).icns")
    {
      return icon
    }
    return NSWorkspace.shared.icon(forFile: path)
  }

  private static let mediaFolderIcons: [String: String] = {
    let home = AppController.home as NSString
    return [
      home.appendingPathComponent("Music"): "MusicFolderIcon",
      home.appendingPathComponent("Movies"): "MovieFolderIcon",
    ]
  }()

  private func requestThumbnail(_ path: String, ready: @escaping @MainActor (NSImage) -> Void) {
    guard !pending.contains(path) else { return }
    pending.insert(path)
    let request = QLThumbnailGenerator.Request(
      fileAt: URL(fileURLWithPath: path),
      size: CGSize(width: Self.size, height: Self.size),
      scale: NSScreen.main?.backingScaleFactor ?? 2,
      representationTypes: .thumbnail
    )
    request.iconMode = true
    QLThumbnailGenerator.shared.generateBestRepresentation(for: request) { representation, _ in
      let image = representation?.cgImage
      DispatchQueue.main.async {
        MainActor.assumeIsolated {
          self.pending.remove(path)
          guard let image else { return }
          let thumbnail = NSImage(cgImage: image, size: NSSize(width: Self.size, height: Self.size))
          self.thumbnails.setObject(thumbnail, forKey: path as NSString)
          ready(thumbnail)
        }
      }
    }
  }
}
