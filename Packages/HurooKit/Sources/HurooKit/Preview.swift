import AppKit
import ImageIO
import Quartz
import QuickLookThumbnailing

/// View > Show Preview: the selected item at the side of the window, as Quick Look draws it, with
/// what Get Info would say of it. With nothing selected it shows the folder; with several items,
/// a pile of their first thumbnails and how many there are.
final class PreviewController: NSViewController {
  private let quickLook = QLPreviewView(frame: .zero, style: .compact)!
  /// In Quick Look's place for several items: their thumbnails piled up.
  private let stack = NSImageView()
  private let name = NSTextField(wrappingLabelWithString: "")
  /// Holds the grid of facts, made anew for each item.
  private let details = NSStackView()
  /// The items shown: a selection change that brings the same ones loads nothing.
  private(set) var shown: [String] = []
  private var pending: Task<Void, Never>?

  override func loadView() {
    quickLook.shouldCloseWithWindow = false
    quickLook.autostarts = true
    name.font = .systemFont(ofSize: 13, weight: .semibold)
    name.alignment = .center
    name.maximumNumberOfLines = 3
    name.lineBreakMode = .byWordWrapping
    name.cell?.truncatesLastVisibleLine = true
    name.isSelectable = true

    let root = NSView()
    stack.imageScaling = .scaleProportionallyUpOrDown
    for view in [quickLook, stack, name, details] as [NSView] {
      view.translatesAutoresizingMaskIntoConstraints = false
      root.addSubview(view)
    }
    let square = quickLook.heightAnchor.constraint(equalTo: quickLook.widthAnchor)
    square.priority = .defaultHigh
    NSLayoutConstraint.activate([
      quickLook.topAnchor.constraint(equalTo: root.safeAreaLayoutGuide.topAnchor, constant: 12),
      quickLook.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 12),
      quickLook.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -12),
      square,
      quickLook.heightAnchor.constraint(greaterThanOrEqualToConstant: 80),
      stack.topAnchor.constraint(equalTo: quickLook.topAnchor),
      stack.bottomAnchor.constraint(equalTo: quickLook.bottomAnchor),
      stack.leadingAnchor.constraint(equalTo: quickLook.leadingAnchor),
      stack.trailingAnchor.constraint(equalTo: quickLook.trailingAnchor),
      name.topAnchor.constraint(equalTo: quickLook.bottomAnchor, constant: 12),
      name.leadingAnchor.constraint(equalTo: root.leadingAnchor, constant: 16),
      name.trailingAnchor.constraint(equalTo: root.trailingAnchor, constant: -16),
      details.topAnchor.constraint(equalTo: name.bottomAnchor, constant: 12),
      details.centerXAnchor.constraint(equalTo: root.centerXAnchor),
      details.leadingAnchor.constraint(greaterThanOrEqualTo: root.leadingAnchor, constant: 16),
      details.bottomAnchor.constraint(lessThanOrEqualTo: root.bottomAnchor, constant: -16),
    ])
    view = root
  }

  override func viewDidLayout() {
    super.viewDidLayout()
    // A wrapping label needs its width to know how many lines it takes.
    name.preferredMaxLayoutWidth = name.frame.width
  }

  /// Shows the selection, or `folder` when nothing is selected.
  func show(_ selection: [String], in folder: String) {
    let items = selection.isEmpty ? [folder] : selection
    guard items != shown else { return }
    shown = items
    pending?.cancel()
    pending = Task {
      // Arrow keys held down go through many items: only the one the selection stops on loads.
      try? await Task.sleep(for: .milliseconds(50))
      guard !Task.isCancelled else { return }
      await load(items)
    }
  }

  /// Shows again what changed on disk.
  func refresh() {
    let items = shown
    shown = []
    if let folder = items.first { show(items, in: folder) }
  }

  private func load(_ items: [String]) async {
    guard items.count == 1, let path = items.first else {
      quickLook.previewItem = nil
      quickLook.isHidden = true
      let top = Array(items.prefix(Self.pileCount))
      stack.image = Self.pile(top.map(Icons.icon(forPath:)))
      stack.isHidden = false
      name.stringValue = String(localized: "\(items.count) items", bundle: .module)
      fill([])
      async let total = Task.detached { Facts.totalSize(items) }.value
      let scale = view.window?.backingScaleFactor ?? 2
      let thumbnails = await Self.thumbnails(top, scale: scale)
      if shown == items {
        stack.image = Self.pile(
          zip(top, thumbnails).map { path, image in
            image.map {
              NSImage(cgImage: $0, size: NSSize(width: CGFloat($0.width) / scale, height: CGFloat($0.height) / scale))
            }
              ?? Icons.icon(forPath: path)
          })
      }
      let size = await total
      guard shown == items, size > 0 else { return }
      fill([(String(localized: "Size:", bundle: .module), Format.size(size))])
      return
    }
    quickLook.isHidden = false
    stack.isHidden = true
    quickLook.previewItem = NSURL(fileURLWithPath: path)
    name.stringValue = FileManager.default.displayName(atPath: path)
    let facts = await Task.detached { Facts(path: path) }.value
    guard shown == items else { return }
    fill(facts.rows)
  }

  /// How many of several items the pile shows, like Finder.
  private static let pileCount = 5
  nonisolated private static let pileSide: CGFloat = 256
  /// Each layer's tilt, the top one first.
  private static let pileAngles: [CGFloat] = [-3, 6, -9, 11, -6]

  /// Quick Look's thumbnails of `paths` as Finder decorates them in icon view, in their order.
  nonisolated private static func thumbnails(_ paths: [String], scale: CGFloat) async -> [CGImage?] {
    await withTaskGroup(of: (Int, CGImage?).self) { group in
      for (index, path) in paths.enumerated() {
        group.addTask {
          let request = QLThumbnailGenerator.Request(
            fileAt: URL(fileURLWithPath: path),
            size: CGSize(width: pileSide, height: pileSide),
            scale: scale,
            representationTypes: .all
          )
          request.iconMode = true
          let image = await withCheckedContinuation { continuation in
            QLThumbnailGenerator.shared.generateBestRepresentation(for: request) { representation, _ in
              continuation.resume(returning: representation?.cgImage)
            }
          }
          return (index, image)
        }
      }
      var images = [CGImage?](repeating: nil, count: paths.count)
      for await (index, image) in group { images[index] = image }
      return images
    }
  }

  /// `images` piled up, the first on top, each turned a little like a heap of prints.
  private static func pile(_ images: [NSImage]) -> NSImage {
    let side = pileSide
    return NSImage(size: NSSize(width: side, height: side), flipped: false) { _ in
      // Small enough that the most tilted layer stays inside the square.
      let box = side * 0.72
      for (index, image) in images.enumerated().reversed() where image.size.width > 0 && image.size.height > 0 {
        let fit = min(box / image.size.width, box / image.size.height)
        let size = NSSize(width: image.size.width * fit, height: image.size.height * fit)
        NSGraphicsContext.saveGraphicsState()
        let transform = NSAffineTransform()
        transform.translateX(by: side / 2, yBy: side / 2)
        transform.rotate(byDegrees: pileAngles[index % pileAngles.count])
        transform.concat()
        image.draw(in: NSRect(x: -size.width / 2, y: -size.height / 2, width: size.width, height: size.height))
        NSGraphicsContext.restoreGraphicsState()
      }
      return true
    }
  }

  private func fill(_ facts: [(String, String)]) {
    let grid = NSGridView(
      views: facts.map { title, value in
        let label = NSTextField(labelWithString: title)
        label.textColor = .secondaryLabelColor
        label.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        let field = NSTextField(labelWithString: value)
        field.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
        field.lineBreakMode = .byTruncatingMiddle
        field.isSelectable = true
        return [label, field]
      })
    grid.rowSpacing = 5
    grid.columnSpacing = 8
    grid.rowAlignment = .firstBaseline
    if grid.numberOfColumns > 0 { grid.column(at: 0).xPlacement = .trailing }
    details.setViews([grid], in: .top)
  }
}

/// What the preview says of a file: its kind, size, dates, and dimensions or duration when it has
/// them. Read off the main thread.
nonisolated private struct Facts: Sendable {
  var kind: String?
  var size: Int?
  var dimensions: (Int, Int)?
  var duration: Double?
  var created: Date?
  var modified: Date?

  init(path: String) {
    let url = URL(fileURLWithPath: path)
    let values = try? url.resourceValues(forKeys: [
      .localizedTypeDescriptionKey, .fileSizeKey, .isDirectoryKey, .creationDateKey, .contentModificationDateKey,
    ])
    kind = values?.localizedTypeDescription
    size = values?.isDirectory == true ? nil : values?.fileSize
    created = values?.creationDate
    modified = values?.contentModificationDate
    let item = MDItemCreateWithURL(nil, url as CFURL)
    let spotlight = { (attribute: CFString) in item.flatMap { MDItemCopyAttribute($0, attribute) } }
    if let width = spotlight(kMDItemPixelWidth) as? Int, let height = spotlight(kMDItemPixelHeight) as? Int,
      width > 0, height > 0
    {
      dimensions = (width, height)
    } else {
      // Spotlight hasn't been everywhere (other volumes): the image's own header.
      dimensions = Self.imageSize(url)
    }
    duration = (spotlight(kMDItemDurationSeconds) as? Double).flatMap { $0 > 0 ? $0 : nil }
  }

  /// What the files among `paths` weigh; folders aren't measured.
  static func totalSize(_ paths: [String]) -> UInt64 {
    paths.reduce(0) { total, path in
      let values = try? URL(fileURLWithPath: path).resourceValues(forKeys: [.fileSizeKey, .isDirectoryKey])
      return total + (values?.isDirectory == true ? 0 : UInt64(values?.fileSize ?? 0))
    }
  }

  private static func imageSize(_ url: URL) -> (Int, Int)? {
    guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
      let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
      let width = properties[kCGImagePropertyPixelWidth] as? Int,
      let height = properties[kCGImagePropertyPixelHeight] as? Int
    else { return nil }
    return (width, height)
  }

  @MainActor var rows: [(String, String)] {
    var rows: [(String, String)] = []
    if let kind { rows.append((String(localized: "Kind:", bundle: .module), kind)) }
    if let size { rows.append((String(localized: "Size:", bundle: .module), Format.size(UInt64(size)))) }
    if let (width, height) = dimensions {
      rows.append((String(localized: "Dimensions:", bundle: .module), "\(width) × \(height)"))
    }
    if let duration {
      let pattern: Duration.TimeFormatStyle.Pattern = duration >= 3600 ? .hourMinuteSecond : .minuteSecond
      rows.append(
        (String(localized: "Duration:", bundle: .module), Duration.seconds(duration).formatted(.time(pattern: pattern)))
      )
    }
    if let created {
      rows.append((String(localized: "Created:", bundle: .module), Format.date(created.timeIntervalSince1970)))
    }
    if let modified {
      rows.append((String(localized: "Modified:", bundle: .module), Format.date(modified.timeIntervalSince1970)))
    }
    return rows
  }
}
