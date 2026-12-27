import AppKit
import HurooCore
import Quartz

/// A row of Quick Open: an item the file index holds, or one opened lately.
struct QuickOpenItem: Equatable {
  let path: String
  let isFolder: Bool
  /// The chars (Unicode scalars) of `path` the query matched.
  var matches: [Int] = []
  /// When it was last opened from Quick Open or in Huroo, in seconds since the Unix epoch: recent ones only.
  var opened: Int64?
}

/// Quick Open, called from any app by a global shortcut: a field that finds files and folders in
/// the whole file index as you type, and lists the ones opened lately before you do. Return opens
/// the selected item (a folder in Huroo), ⌘Return shows it in Huroo, ⌘Y previews it, ⌘C copies
/// its path, and it drags out to other apps.
///
/// It never makes Huroo the active app: the app in front stays in front, and a file opens over
/// it. Only what shows something in Huroo activates it.
final class QuickOpenController: NSWindowController, NSWindowDelegate, NSTextFieldDelegate, NSTableViewDataSource,
  NSTableViewDelegate
{
  static let limit: UInt32 = 50
  static let recentLimit: UInt32 = 10
  private static let visibleRows = 9
  private static let width: CGFloat = 680
  private static let rowHeight: CGFloat = 44
  private static let fieldHeight: CGFloat = 56
  private static let listInset: CGFloat = 6
  private static let noticeHeight: CGFloat = 36
  private static let footerHeight: CGFloat = 32

  let field = NSTextField()
  let table = NSTableView()
  private let scrollView = NSScrollView()
  /// Says why the list is empty.
  let message = NSTextField(labelWithString: "")
  /// Protected folders not searched yet, or the offer to open at login.
  let notice = NSTextField(labelWithString: "")
  private let noticeButtons = NSStackView()
  private let noticeBar = NSView()
  private let count = NSTextField(labelWithString: "")
  private(set) var items: [QuickOpenItem] = []
  private(set) var total = 0
  private let store: Store
  private let indexer: FileIndexer?
  /// The searcher for the index in use: a rebuilt index gets a new one.
  private var searcher: (index: FileIndex, searcher: IndexSearcher)?
  private var generation = 0
  /// The query `items` were found for.
  private(set) var shownQuery: String?
  /// A Return typed before the results caught up with the field; carries `reveal`.
  private var pendingOpen: Bool?
  private var previewing = false
  /// Opens a folder in Huroo, or with `reveal` shows an item in its folder.
  var showInHuroo: ((_ path: String, _ reveal: Bool) -> Void)?

  init(store: Store, indexer: FileIndexer?) {
    self.store = store
    self.indexer = indexer
    let panel = QuickOpenPanel(
      contentRect: NSRect(x: 0, y: 0, width: Self.width, height: Self.fieldHeight),
      styleMask: [.titled, .fullSizeContentView, .nonactivatingPanel],
      backing: .buffered,
      defer: true
    )
    super.init(window: panel)
    panel.titlebarAppearsTransparent = true
    panel.titleVisibility = .hidden
    panel.title = String(localized: "Quick Open", bundle: .module)
    for button in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
      panel.standardWindowButton(button)?.isHidden = true
    }
    panel.isMovable = false
    panel.isReleasedWhenClosed = false
    panel.hidesOnDeactivate = false
    panel.level = .popUpMenu
    panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient, .ignoresCycle]
    panel.delegate = self
    // Quick Look looks for its controller there, before the browser window's.
    panel.nextResponder = self
    panel.keyEquivalent = { [weak self] event in self?.keyEquivalent(event) ?? false }
    layout(in: panel)
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) { fatalError() }

  var isShown: Bool { window?.isVisible == true }

  private func layout(in panel: NSPanel) {
    let background = NSVisualEffectView()
    background.material = .popover
    background.state = .active
    background.blendingMode = .behindWindow
    panel.contentView = background

    let icon = NSImageView(image: NSImage(systemSymbolName: "magnifyingglass", accessibilityDescription: nil)!)
    icon.symbolConfiguration = .init(pointSize: 18, weight: .medium)
    icon.contentTintColor = .secondaryLabelColor

    field.placeholderString = String(localized: "Find Files and Folders", bundle: .module)
    field.setAccessibilityIdentifier("quickOpen")
    field.font = .systemFont(ofSize: 22)
    field.isBordered = false
    field.drawsBackground = false
    field.focusRingType = .none
    field.cell?.lineBreakMode = .byTruncatingTail
    field.delegate = self

    let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("item"))
    table.addTableColumn(column)
    table.headerView = nil
    table.style = .plain
    table.rowHeight = Self.rowHeight
    table.intercellSpacing = .zero
    table.backgroundColor = .clear
    table.refusesFirstResponder = true
    table.dataSource = self
    table.delegate = self
    table.target = self
    table.action = #selector(clicked)
    table.setDraggingSourceOperationMask(.every, forLocal: false)
    scrollView.documentView = table
    scrollView.drawsBackground = false
    scrollView.hasVerticalScroller = true
    scrollView.autohidesScrollers = true
    scrollView.automaticallyAdjustsContentInsets = false
    scrollView.contentInsets = NSEdgeInsets(top: Self.listInset, left: 0, bottom: Self.listInset, right: 0)
    let separator = NSBox()
    separator.boxType = .separator
    message.font = .systemFont(ofSize: 13)
    message.textColor = .secondaryLabelColor
    message.lineBreakMode = .byTruncatingTail

    notice.font = .systemFont(ofSize: 12)
    notice.textColor = .secondaryLabelColor
    notice.lineBreakMode = .byTruncatingTail
    notice.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
    noticeButtons.spacing = 8
    let noticeLine = NSBox()
    noticeLine.boxType = .separator
    for view in [noticeLine, notice, noticeButtons] as [NSView] {
      view.translatesAutoresizingMaskIntoConstraints = false
      noticeBar.addSubview(view)
    }
    noticeBar.isHidden = true

    count.font = .systemFont(ofSize: 11)
    count.textColor = .tertiaryLabelColor
    let footer = Self.footer(count: count)

    for view in [icon, field, separator, scrollView, message, noticeBar, footer] as [NSView] {
      view.translatesAutoresizingMaskIntoConstraints = false
      background.addSubview(view)
    }
    NSLayoutConstraint.activate([
      icon.leadingAnchor.constraint(equalTo: background.leadingAnchor, constant: 20),
      icon.centerYAnchor.constraint(equalTo: background.topAnchor, constant: Self.fieldHeight / 2),
      field.leadingAnchor.constraint(equalTo: icon.trailingAnchor, constant: 10),
      field.trailingAnchor.constraint(equalTo: background.trailingAnchor, constant: -20),
      field.centerYAnchor.constraint(equalTo: icon.centerYAnchor),
      separator.leadingAnchor.constraint(equalTo: background.leadingAnchor),
      separator.trailingAnchor.constraint(equalTo: background.trailingAnchor),
      separator.topAnchor.constraint(equalTo: background.topAnchor, constant: Self.fieldHeight),
      scrollView.leadingAnchor.constraint(equalTo: background.leadingAnchor, constant: 8),
      scrollView.trailingAnchor.constraint(equalTo: background.trailingAnchor, constant: -8),
      scrollView.topAnchor.constraint(equalTo: background.topAnchor, constant: Self.fieldHeight),
      scrollView.bottomAnchor.constraint(equalTo: noticeBar.topAnchor),
      message.leadingAnchor.constraint(equalTo: background.leadingAnchor, constant: 20),
      message.trailingAnchor.constraint(lessThanOrEqualTo: background.trailingAnchor, constant: -20),
      message.centerYAnchor.constraint(equalTo: scrollView.centerYAnchor),
      noticeBar.leadingAnchor.constraint(equalTo: background.leadingAnchor),
      noticeBar.trailingAnchor.constraint(equalTo: background.trailingAnchor),
      noticeBar.bottomAnchor.constraint(equalTo: footer.topAnchor),
      noticeLine.leadingAnchor.constraint(equalTo: noticeBar.leadingAnchor),
      noticeLine.trailingAnchor.constraint(equalTo: noticeBar.trailingAnchor),
      noticeLine.topAnchor.constraint(equalTo: noticeBar.topAnchor),
      notice.leadingAnchor.constraint(equalTo: noticeBar.leadingAnchor, constant: 20),
      notice.centerYAnchor.constraint(equalTo: noticeBar.centerYAnchor),
      noticeButtons.leadingAnchor.constraint(greaterThanOrEqualTo: notice.trailingAnchor, constant: 12),
      noticeButtons.trailingAnchor.constraint(equalTo: noticeBar.trailingAnchor, constant: -16),
      noticeButtons.centerYAnchor.constraint(equalTo: noticeBar.centerYAnchor),
      footer.leadingAnchor.constraint(equalTo: background.leadingAnchor),
      footer.trailingAnchor.constraint(equalTo: background.trailingAnchor),
      footer.bottomAnchor.constraint(equalTo: background.bottomAnchor),
      footer.heightAnchor.constraint(equalToConstant: Self.footerHeight),
    ])
    noticeHeightConstraint = noticeBar.heightAnchor.constraint(equalToConstant: 0)
    noticeHeightConstraint?.isActive = true
  }

  private var noticeHeightConstraint: NSLayoutConstraint?

  /// The keys the panel answers to, and how many items matched.
  private static func footer(count: NSTextField) -> NSView {
    let hints = [
      ("↩", String(localized: "Open", bundle: .module)),
      ("⌘↩", String(localized: "Show in Huroo", bundle: .module)),
      ("⌘Y", String(localized: "Quick Look", bundle: .module)),
      ("⌘C", String(localized: "Copy Path", bundle: .module)),
    ]
    let items = hints.map { key, action in
      let label = NSTextField(labelWithString: action)
      label.font = .systemFont(ofSize: 11)
      label.textColor = .secondaryLabelColor
      let item = NSStackView(views: [KeyCap(key), label])
      item.spacing = 6
      return item
    }
    let keys = NSStackView(views: items)
    keys.spacing = 18
    // The count takes the room left, not the first key.
    keys.setHuggingPriority(.required, for: .horizontal)
    count.alignment = .right
    let line = NSBox()
    line.boxType = .separator
    let footer = NSView()
    for view in [line, keys, count] {
      view.translatesAutoresizingMaskIntoConstraints = false
      footer.addSubview(view)
    }
    NSLayoutConstraint.activate([
      line.leadingAnchor.constraint(equalTo: footer.leadingAnchor),
      line.trailingAnchor.constraint(equalTo: footer.trailingAnchor),
      line.topAnchor.constraint(equalTo: footer.topAnchor),
      keys.leadingAnchor.constraint(equalTo: footer.leadingAnchor, constant: 16),
      keys.centerYAnchor.constraint(equalTo: footer.centerYAnchor),
      count.leadingAnchor.constraint(greaterThanOrEqualTo: keys.trailingAnchor, constant: 12),
      count.trailingAnchor.constraint(equalTo: footer.trailingAnchor, constant: -16),
      count.centerYAnchor.constraint(equalTo: footer.centerYAnchor),
    ])
    return footer
  }

  // MARK: Showing

  /// Shows it empty, with the items opened lately, in the upper part of the screen with the
  /// pointer; again closes it.
  func toggle() {
    if isShown, window?.isKeyWindow == true {
      close()
    } else {
      show()
    }
  }

  /// Shows it; `updating: false` leaves finding the items to the caller.
  func show(updating: Bool = true) {
    guard let panel = window else { return }
    let mouse = NSEvent.mouseLocation
    let screen = NSScreen.screens.first { NSMouseInRect(mouse, $0.frame, false) } ?? NSScreen.main
    if let area = screen?.visibleFrame {
      let width = min(Self.width, area.width - 40)
      let height = Self.height(rows: max(items.count, 1), notice: !noticeBar.isHidden)
      panel.setFrame(
        NSRect(x: area.midX - width / 2, y: area.maxY - area.height * 0.18 - height, width: width, height: height),
        display: false)
    }
    field.stringValue = ""
    panel.makeKeyAndOrderFront(nil)
    panel.makeFirstResponder(field)
    if updating { Task { await update() } }
  }

  override func close() {
    guard isShown else { return }
    if previewing, let preview = QLPreviewPanel.shared(), preview.isVisible { preview.orderOut(nil) }
    window?.orderOut(nil)
    pendingOpen = nil
  }

  func windowDidResignKey(_ notification: Notification) {
    // Quick Look takes the keys while it shows the selection.
    if previewing, QLPreviewPanel.sharedPreviewPanelExists(), QLPreviewPanel.shared()?.isVisible == true { return }
    close()
  }

  private static func height(rows: Int, notice: Bool) -> CGFloat {
    fieldHeight + CGFloat(min(rows, visibleRows)) * rowHeight + listInset * 2 + (notice ? noticeHeight : 0)
      + footerHeight
  }

  /// Grows down from the field to fit the rows, the message saying there are none, and the notice.
  private func resize() {
    guard let panel = window else { return }
    var frame = panel.frame
    let height = Self.height(rows: max(items.count, 1), notice: !noticeBar.isHidden)
    frame.origin.y += frame.height - height
    frame.size.height = height
    panel.setFrame(frame, display: true)
  }

  // MARK: Results

  func controlTextDidChange(_ notification: Notification) {
    Task { await update() }
  }

  /// Finds the field's items, or the recent ones while it is empty; a later keystroke wins.
  func update() async {
    generation += 1
    let generation = generation
    let typed = field.stringValue
    let query = typed.trimmingCharacters(in: .whitespaces)
    var found: [QuickOpenItem] = []
    var total = 0
    var empty: String?
    if query.isEmpty {
      let (store, home, limit) = (store, AppController.home, Self.recentLimit)
      found = await Task.detached { Self.recents(store: store, home: home, limit: limit) }.value
      total = found.count
      empty = String(localized: "Type to find files and folders in your home folder", bundle: .module)
    } else if let searcher = currentSearcher() {
      let (store, home, limit) = (store, AppController.home, Self.limit)
      let (rows, matched) = await Task.detached {
        let results = searcher.quickOpen(query: query, limit: limit, home: home, store: store)
        let listing = results.listing
        let rows = (0..<listing.len()).compactMap { listing.row(index: $0) }.map { row in
          (row, matchPositions(path: row.path, query: query).map(Int.init))
        }
        return (rows, Int(results.total))
      }.value
      found = rows.map { row, matches in QuickOpenItem(path: row.path, isFolder: Format.isFolder(row), matches: matches)
      }
      total = matched
      empty = String(localized: "No file or folder matches", bundle: .module)
    } else if let indexer {
      empty = String(localized: "Indexing your home folder…", bundle: .module)
      Task {
        await indexer.ready()
        if self.generation == generation, self.isShown, indexer.index != nil { await self.update() }
      }
    } else {
      empty = String(localized: "Quick Open needs the file index", bundle: .module)
    }
    guard generation == self.generation else { return }
    items = found
    self.total = total
    shownQuery = typed
    table.reloadData()
    if !found.isEmpty { table.selectRowIndexes([0], byExtendingSelection: false) }
    message.stringValue = found.isEmpty ? (empty ?? "") : ""
    count.stringValue =
      query.isEmpty
      ? ""
      : total > found.count
        ? String(localized: "best \(found.count) of \(total)", bundle: .module)
        : String(localized: "\(total) matches", bundle: .module)
    updateNotice(searching: !query.isEmpty)
    resize()
    scrollView.contentView.scroll(to: NSPoint(x: 0, y: -Self.listInset))
    scrollView.reflectScrolledClipView(scrollView.contentView)
    if let reveal = pendingOpen {
      pendingOpen = nil
      open(reveal: reveal)
    }
  }

  private func currentSearcher() -> IndexSearcher? {
    guard let index = indexer?.index else { return nil }
    if searcher?.index !== index { searcher = (index, index.searcher()) }
    return searcher?.searcher
  }

  /// Items opened and folders visited in Huroo, the latest first; home left out.
  nonisolated static func recents(store: Store, home: String, limit: UInt32) -> [QuickOpenItem] {
    var items: [QuickOpenItem] = []
    for item in store.opened(limit: limit) {
      var isDirectory: ObjCBool = false
      FileManager.default.fileExists(atPath: item.path, isDirectory: &isDirectory)
      let package = (try? URL(fileURLWithPath: item.path).resourceValues(forKeys: [.isPackageKey]))?.isPackage
      let isFolder = isDirectory.boolValue && package != true
      items.append(QuickOpenItem(path: item.path, isFolder: isFolder, opened: item.opened))
    }
    let opened = Set(items.map(\.path))
    for folder in store.jump(query: "", here: nil, places: [], home: home, limit: limit + 1)
    where folder.path != home && !opened.contains(folder.path) {
      items.append(QuickOpenItem(path: folder.path, isFolder: true, opened: folder.visited))
    }
    items.sort { ($0.opened ?? 0) > ($1.opened ?? 0) }
    return Array(items.prefix(Int(limit)))
  }

  // MARK: Notice

  /// Under the results: the protected folders the index doesn't hold yet, else once the offer
  /// to open Huroo at login, which keeps Quick Open ready.
  private func updateNotice(searching: Bool) {
    let closed = FileIndexer.names(of: indexer?.closed ?? [])
    for button in noticeButtons.arrangedSubviews { button.removeFromSuperview() }
    if searching, !closed.isEmpty {
      let names = closed.formatted(.list(type: .and))
      notice.stringValue = String(localized: "Not searched yet: \(names)", bundle: .module)
      noticeButtons.addArrangedSubview(
        Self.button(String(localized: "Search There Too", bundle: .module), "searchClosed", self, #selector(readClosed))
      )
    } else if !((try? store.offeredLoginItem()) ?? true), !LoginItem.isEnabled {
      notice.stringValue = String(
        localized: "Open Huroo at login, so that Quick Open is always ready?", bundle: .module)
      noticeButtons.addArrangedSubview(
        Self.button(String(localized: "Not Now", bundle: .module), "notNow", self, #selector(declineLoginItem)))
      noticeButtons.addArrangedSubview(
        Self.button(
          String(localized: "Open at Login", bundle: .module), "openAtLogin", self, #selector(acceptLoginItem)))
    } else {
      notice.stringValue = ""
    }
    noticeBar.isHidden = notice.stringValue.isEmpty
    noticeHeightConstraint?.constant = noticeBar.isHidden ? 0 : Self.noticeHeight
  }

  private static func button(_ title: String, _ identifier: String, _ target: AnyObject, _ action: Selector)
    -> NSButton
  {
    let button = NSButton(title: title, target: target, action: action)
    button.controlSize = .small
    button.bezelStyle = .push
    button.identifier = NSUserInterfaceItemIdentifier(identifier)
    return button
  }

  /// Reads the protected folders, which makes macOS ask about each, so that the index enters them.
  @objc private func readClosed() {
    guard let indexer else { return }
    let closed = indexer.closed
    close()
    Task {
      for folder in closed {
        _ = await Task.detached { try? FileManager.default.contentsOfDirectory(atPath: folder) }.value
        indexer.didRead(folder, walked: false)
      }
    }
  }

  @objc private func acceptLoginItem() {
    try? store.setOfferedLoginItem()
    do {
      try LoginItem.set(true)
    } catch {
      log.error("cannot open at login: \(error.localizedDescription, privacy: .public)")
    }
    updateNotice(searching: false)
    resize()
  }

  @objc private func declineLoginItem() {
    try? store.setOfferedLoginItem()
    updateNotice(searching: false)
    resize()
  }

  // MARK: Keys

  func control(_ control: NSControl, textView: NSTextView, doCommandBy selector: Selector) -> Bool {
    switch selector {
    case #selector(NSResponder.moveDown(_:)): move(1)
    case #selector(NSResponder.moveUp(_:)): move(-1)
    case #selector(NSResponder.pageDown(_:)), #selector(NSResponder.scrollPageDown(_:)): move(Self.visibleRows - 1)
    case #selector(NSResponder.pageUp(_:)), #selector(NSResponder.scrollPageUp(_:)): move(1 - Self.visibleRows)
    case #selector(NSResponder.insertNewline(_:)): open(reveal: false)
    case #selector(NSResponder.cancelOperation(_:)): close()
    default: return false
    }
    return true
  }

  /// ⌘Return, ⌘Y and ⌘C reach the panel as key equivalents, before the field.
  private func keyEquivalent(_ event: NSEvent) -> Bool {
    let modifiers = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
    guard modifiers == .command else { return false }
    switch event.charactersIgnoringModifiers {
    case "\r": open(reveal: true)
    case "y": togglePreview()
    case "c":
      // Selected text in the field copies as text.
      if let editor = field.currentEditor(), editor.selectedRange.length > 0 { return false }
      copyPath()
    default: return false
    }
    return true
  }

  private func move(_ step: Int) {
    guard !items.isEmpty else { return }
    let row = min(max(table.selectedRow + step, 0), items.count - 1)
    table.selectRowIndexes([row], byExtendingSelection: false)
    table.scrollRowToVisible(row)
  }

  var selected: QuickOpenItem? {
    items.indices.contains(table.selectedRow) ? items[table.selectedRow] : nil
  }

  /// Opens the selected item: a folder in Huroo, anything else in its app; with `reveal`, shows
  /// it in its folder in Huroo.
  func open(reveal: Bool) {
    guard shownQuery == field.stringValue else {
      pendingOpen = reveal
      return
    }
    guard let item = selected else {
      NSSound.beep()
      return
    }
    close()
    open(item, reveal: reveal)
  }

  private func open(_ item: QuickOpenItem, reveal: Bool) {
    let store = store
    Task.detached { try? store.recordOpened(path: item.path) }
    if reveal || item.isFolder {
      showInHuroo?(item.path, reveal)
    } else {
      NSWorkspace.shared.open(URL(fileURLWithPath: item.path))
    }
  }

  @objc private func clicked() {
    guard items.indices.contains(table.clickedRow) else { return }
    let item = items[table.clickedRow]
    close()
    open(item, reveal: NSApp.currentEvent?.modifierFlags.contains(.command) == true)
  }

  private func copyPath() {
    guard let item = selected else { return }
    NSPasteboard.general.clearContents()
    NSPasteboard.general.setString(item.path, forType: .string)
  }

  // MARK: Quick Look

  private func togglePreview() {
    guard selected != nil, let panel = QLPreviewPanel.shared() else { return }
    if QLPreviewPanel.sharedPreviewPanelExists() && panel.isVisible {
      panel.orderOut(nil)
    } else {
      panel.makeKeyAndOrderFront(nil)
    }
  }

  func tableViewSelectionDidChange(_ notification: Notification) {
    if previewing, let panel = QLPreviewPanel.shared(), panel.isVisible { panel.reloadData() }
  }

  // QLPreviewPanelController is an NSObject category, so these are nonisolated;
  // AppKit only calls them on the main thread.
  nonisolated override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool { true }

  nonisolated override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
    let panel = panel!
    MainActor.assumeIsolated {
      previewing = true
      panel.dataSource = self
      panel.delegate = self
      panel.reloadData()
    }
  }

  nonisolated override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
    let panel = panel!
    MainActor.assumeIsolated {
      panel.dataSource = nil
      panel.delegate = nil
      previewing = false
      if isShown { window?.makeKey() }
    }
  }

  // MARK: Table

  func numberOfRows(in tableView: NSTableView) -> Int { items.count }

  func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
    let identifier = NSUserInterfaceItemIdentifier("quickOpenItem")
    let cell = tableView.makeView(withIdentifier: identifier, owner: nil) as? QuickOpenCell ?? QuickOpenCell()
    cell.identifier = identifier
    cell.show(items[row])
    return cell
  }

  func tableView(_ tableView: NSTableView, rowViewForRow row: Int) -> NSTableRowView? {
    SuggestionRowView()
  }

  /// Rows drag out as files, to any app.
  func tableView(_ tableView: NSTableView, pasteboardWriterForRow row: Int) -> (any NSPasteboardWriting)? {
    items.indices.contains(row) ? NSURL(fileURLWithPath: items[row].path) : nil
  }
}

extension QuickOpenController: QLPreviewPanelDataSource, QLPreviewPanelDelegate {
  nonisolated func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int {
    MainActor.assumeIsolated { selected == nil ? 0 : 1 }
  }

  nonisolated func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> (any QLPreviewItem)! {
    let path = MainActor.assumeIsolated { selected?.path }
    return path.map { NSURL(fileURLWithPath: $0) }
  }

  /// Up and down in the preview move the selection.
  nonisolated func previewPanel(_ panel: QLPreviewPanel!, handle event: NSEvent!) -> Bool {
    guard event.type == .keyDown, [KeyCode.down, KeyCode.up].contains(event.keyCode) else { return false }
    let down = event.keyCode == KeyCode.down
    return MainActor.assumeIsolated {
      move(down ? 1 : -1)
      return true
    }
  }
}

/// Takes the keys without making Huroo the active app; ⌘ keys go to the controller first.
final class QuickOpenPanel: NSPanel {
  var keyEquivalent: ((NSEvent) -> Bool)?

  override var canBecomeKey: Bool { true }

  override func performKeyEquivalent(with event: NSEvent) -> Bool {
    if keyEquivalent?(event) == true { return true }
    return super.performKeyEquivalent(with: event)
  }
}

/// An item's icon and name, the folder it is in under it, the characters the query matched in
/// color, and when it was opened for a recent one.
final class QuickOpenCell: NSTableCellView {
  private static let nameFont = NSFont.systemFont(ofSize: 14, weight: .medium)
  private static let locationFont = NSFont.systemFont(ofSize: 11)
  private static let ago: RelativeDateTimeFormatter = {
    let formatter = RelativeDateTimeFormatter()
    formatter.unitsStyle = .short
    formatter.dateTimeStyle = .named
    return formatter
  }()

  private let icon = NSImageView()
  private let name = NSTextField(labelWithString: "")
  private let location = NSTextField(labelWithString: "")
  private let opened = NSTextField(labelWithString: "")

  init() {
    super.init(frame: .zero)
    location.textColor = .secondaryLabelColor
    opened.font = .systemFont(ofSize: 11)
    opened.textColor = .tertiaryLabelColor
    opened.setContentCompressionResistancePriority(.required, for: .horizontal)
    opened.translatesAutoresizingMaskIntoConstraints = false
    addSubview(opened)
    let text = NSStackView(views: [name, location])
    text.orientation = .vertical
    text.alignment = .leading
    text.spacing = 1
    let row = NSStackView(views: [icon, text])
    row.spacing = 10
    row.translatesAutoresizingMaskIntoConstraints = false
    addSubview(row)
    NSLayoutConstraint.activate([
      icon.widthAnchor.constraint(equalToConstant: 26),
      icon.heightAnchor.constraint(equalToConstant: 26),
      row.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 8),
      row.trailingAnchor.constraint(lessThanOrEqualTo: opened.leadingAnchor, constant: -12),
      row.centerYAnchor.constraint(equalTo: centerYAnchor),
      opened.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -12),
      opened.centerYAnchor.constraint(equalTo: centerYAnchor),
    ])
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) { fatalError() }

  func show(_ item: QuickOpenItem) {
    let path = item.path
    let scalars = path.unicodeScalars
    let nameAt = scalars.lastIndex(of: "/").map { scalars.distance(from: scalars.startIndex, to: $0) + 1 } ?? 0
    icon.image = Icons.shared.icon(path: path, isFolder: item.isFolder)
    name.attributedStringValue = SuggestionCell.highlight(
      String(scalars.dropFirst(nameAt)), at: item.matches.filter { $0 >= nameAt }.map { $0 - nameAt },
      font: Self.nameFont, matchFont: .systemFont(ofSize: 14, weight: .bold), color: .labelColor,
      lineBreak: .byTruncatingMiddle)

    // The folder it is in, under home as "~".
    let home = AppController.home
    let homeLength = home.unicodeScalars.count
    let folderEnd = max(nameAt - 1, 0)
    let underHome = path.hasPrefix(home + "/")
    let shown =
      underHome
      ? "~" + String(String.UnicodeScalarView(scalars.dropFirst(homeLength).prefix(folderEnd - homeLength)))
      : String(String.UnicodeScalarView(scalars.prefix(max(folderEnd, 1))))
    let inFolder =
      underHome
      ? item.matches.filter { $0 >= homeLength && $0 < folderEnd }.map { $0 - homeLength + 1 }
      : item.matches.filter { $0 < folderEnd }
    location.attributedStringValue = SuggestionCell.highlight(
      shown, at: inFolder, font: Self.locationFont, matchFont: .systemFont(ofSize: 11, weight: .semibold),
      color: .secondaryLabelColor, lineBreak: .byTruncatingMiddle)
    // Under a minute reads "now", not "3 sec. ago".
    let now = Date.now.timeIntervalSince1970
    opened.stringValue =
      item.opened.map {
        let age = TimeInterval($0) - now
        return Self.ago.localizedString(fromTimeInterval: age > -60 ? 0 : age)
      } ?? ""
  }
}
