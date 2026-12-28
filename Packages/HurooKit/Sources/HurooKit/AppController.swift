import AppKit
import HurooCore

/// The app: its browser windows and their tabs, saved as they change and opened again at launch.
public final class AppController: NSObject, NSApplicationDelegate, NSMenuItemValidation {
  let options: LaunchOptions
  let store: Store
  let pro: ProController
  /// Name searches under home match against it; nil with `HUROO_INDEX=0`.
  let indexer: FileIndexer?
  private(set) var windows: [BrowserWindowController] = []
  private var savePending = false
  /// Quitting: windows closing now must not empty the saved session.
  private var terminating = false
  /// Quick Open's global shortcut; nil when the user turned it off.
  private(set) var quickOpenShortcut: Shortcut?
  /// The shortcut while registered: nil when off, or when another app holds it.
  private(set) var quickOpenHotKey: GlobalHotKey?
  private(set) lazy var quickOpen: QuickOpenController = {
    let controller = QuickOpenController(store: store, indexer: indexer)
    controller.showInHuroo = { [weak self] path, reveal in self?.show(path, reveal: reveal) }
    return controller
  }()
  private var settings: SettingsWindowController?
  /// Huroo > Check for Updates: the updater lives in the app target, release builds only.
  public var checkForUpdates: (target: AnyObject, action: Selector)?
  #if DEBUG
    var control: ControlServer?
  #endif

  public convenience init(options: LaunchOptions) {
    self.init(options: options, store: options.openStore())
  }

  init(options: LaunchOptions, store: Store) {
    self.options = options
    self.store = store
    pro = ProController(store: store)
    indexer = options.index ? FileIndexer(store: store, snapshot: options.indexFile) : nil
    let stored = (try? store.quickOpenShortcut()) ?? nil
    quickOpenShortcut = stored.map { $0.isEmpty ? nil : Shortcut(stored: $0) ?? .quickOpenDefault } ?? .quickOpenDefault
    super.init()
  }

  public func applicationDidFinishLaunching(_ notification: Notification) {
    NSApp.mainMenu = MainMenu.make(checkForUpdates: checkForUpdates)
    #if DEBUG
      startControl()
    #endif
    launch()
    indexer?.start()
    // Benchmarks and snapshots quit at once: no shortcut to take from the user's Huroo.
    if options.bench == nil && options.snapshot == nil { registerQuickOpen() }
    NSApp.activate()
    pro.recordUse()
    Task { await pro.validateIfNeeded() }
  }

  /// A Mac left on with Huroo open counts one day of the trial each day it is used.
  public func applicationDidBecomeActive(_ notification: Notification) {
    pro.recordUse()
  }

  /// Huroo > Huroo Pro…
  @objc public func showPro(_ sender: Any?) {
    ProWindowController.show(pro)
  }

  /// View > Show Folder Sizes. While Pro is locked, turning it on opens the Huroo Pro window:
  /// the sizes show once a trial starts or a license is activated.
  @objc public func toggleFolderSizes(_ sender: Any?) {
    let shows = !showsFolderSizes
    do {
      try store.setShowsFolderSizes(shows: shows)
    } catch {
      log.error("cannot save the folder sizes setting: \(FileOperations.message(error), privacy: .public)")
    }
    if shows { _ = pro.unlock(.folderSizes) }
    NotificationCenter.default.post(name: BrowserController.folderSizesDidChange, object: nil)
  }

  private var showsFolderSizes: Bool { pro.unlocked && ((try? store.showsFolderSizes()) ?? false) }

  public func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
    if menuItem.action == #selector(toggleFolderSizes(_:)) { menuItem.state = showsFolderSizes ? .on : .off }
    return true
  }

  public func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
    saveSession()
    indexer?.saveNow()
    terminating = true
    return .terminateNow
  }

  /// With Quick Open on, Huroo keeps running without windows, so that its shortcut keeps working.
  public func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
    quickOpenHotKey == nil
  }

  /// A click on the Dock icon without windows opens one.
  public func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
    if !windows.contains(where: { $0.window?.isVisible == true }) { newWindow(nil) }
    return true
  }

  // MARK: Quick Open

  /// File > Quick Open, or its global shortcut from any app.
  @objc public func showQuickOpen(_ sender: Any?) {
    quickOpen.toggle()
  }

  /// Huroo > Settings…
  @objc public func showSettings(_ sender: Any?) {
    if settings == nil { settings = SettingsWindowController(app: self) }
    settings?.show()
  }

  /// Turns Quick Open's shortcut on with `shortcut`, or off with nil, and remembers it.
  func setQuickOpenShortcut(_ shortcut: Shortcut?) {
    do {
      try store.setQuickOpenShortcut(shortcut: shortcut?.stored ?? "")
    } catch {
      log.error("cannot save the Quick Open shortcut: \(FileOperations.message(error), privacy: .public)")
    }
    quickOpenShortcut = shortcut
    registerQuickOpen()
  }

  /// While the Settings window records a shortcut, the current one must not fire.
  func suspendQuickOpenShortcut(_ suspended: Bool) {
    if suspended {
      quickOpenHotKey?.unregister()
      quickOpenHotKey = nil
    } else {
      registerQuickOpen()
    }
  }

  private func registerQuickOpen() {
    quickOpenHotKey?.unregister()
    quickOpenHotKey = quickOpenShortcut.flatMap { shortcut in
      GlobalHotKey(shortcut) { [weak self] in self?.quickOpen.toggle() }
    }
    if let shortcut = quickOpenShortcut, quickOpenHotKey == nil {
      log.error("Quick Open's shortcut \(shortcut.display, privacy: .public) is taken by another app")
    }
    let item = NSApp.mainMenu?.items.lazy.compactMap(\.submenu).flatMap(\.items)
      .first { $0.action == #selector(showQuickOpen(_:)) }
    item?.keyEquivalent = quickOpenShortcut?.keyEquivalent ?? ""
    item?.keyEquivalentModifierMask = quickOpenShortcut?.modifiers ?? []
  }

  /// Opens a folder in a new tab of the front window, or a new window; with `reveal`, shows
  /// `path` selected in its folder. Huroo comes to the front.
  func show(_ path: String, reveal: Bool) {
    let folder = reveal ? (path as NSString).deletingLastPathComponent : path
    let front = NSApp.orderedWindows.lazy.compactMap { self.controller(for: $0) }.first ?? windows.last
    let select = reveal ? path : nil
    let tab = front.map { openTab(at: folder, select: select, nextTo: $0) } ?? openWindow(at: folder, select: select)
    tab.window?.makeKeyAndOrderFront(nil)
    // From Quick Open the app in front never yields, so a plain activate() is refused.
    NSApp.activate(ignoringOtherApps: true)
  }

  /// `HUROO_DIR` alone when given, else the windows of last time, else home. The first window
  /// runs the search, snapshot or benchmark asked for.
  func launch() {
    let session = options.directory == nil ? (try? store.session()) ?? [] : []
    if session.isEmpty {
      let controller = makeWindow(at: options.directory ?? Self.home, launchTasks: true)
      controller.window?.center()
      controller.showWindow(nil)
    } else {
      restore(session)
    }
  }

  // MARK: Windows and tabs

  /// File > New Window: home, cascaded from the front window.
  @objc public func newWindow(_ sender: Any?) {
    openWindow(at: Self.home)
  }

  @discardableResult
  func openWindow(at dir: String, select: String? = nil) -> BrowserWindowController {
    let controller = makeWindow(at: dir, select: select)
    if let window = controller.window {
      if let front = NSApp.orderedWindows.first(where: { self.controller(for: $0) != nil }) {
        window.setFrame(front.frame, display: false)
        window.cascadeTopLeft(from: front.cascadeTopLeft(from: .zero))
      } else {
        window.center()
      }
    }
    controller.showWindow(nil)
    return controller
  }

  /// A tab right after `neighbor`'s, made the selected one.
  @discardableResult
  func openTab(at dir: String, select: String? = nil, nextTo neighbor: BrowserWindowController)
    -> BrowserWindowController
  {
    let controller = makeWindow(at: dir, select: select)
    if let window = controller.window, let host = neighbor.window {
      host.addTabbedWindow(window, ordered: .above)
      controller.showWindow(nil)
    }
    scheduleSave()
    return controller
  }

  private func makeWindow(at dir: String, select: String? = nil, second: String? = nil, launchTasks: Bool = false)
    -> BrowserWindowController
  {
    let controller = BrowserWindowController(
      app: self, directory: dir, select: select, second: second, launchTasks: launchTasks)
    windows.append(controller)
    return controller
  }

  func windowWillClose(_ controller: BrowserWindowController) {
    windows.removeAll { $0 === controller }
    scheduleSave()
  }

  func controller(for window: NSWindow) -> BrowserWindowController? {
    windows.first { $0.window === window }
  }

  static var home: String { FileManager.default.homeDirectoryForCurrentUser.path }

  // MARK: Session

  /// Saves once the current event is handled: a burst of changes writes once.
  func scheduleSave() {
    guard !savePending, !terminating else { return }
    savePending = true
    Task {
      savePending = false
      saveSession()
    }
  }

  func saveSession() {
    guard !terminating else { return }
    do {
      try store.saveSession(windows: session())
    } catch {
      log.error("cannot save the windows: \(FileOperations.message(error), privacy: .public)")
    }
  }

  /// The windows, frontmost first, each with its tabs in order.
  func session() -> [SessionWindow] {
    var seen = Set<ObjectIdentifier>()
    var saved: [SessionWindow] = []
    // Windows not on screen (tests, minimized) come after the ordered ones.
    for window in NSApp.orderedWindows + windows.compactMap(\.window) {
      guard controller(for: window) != nil, !seen.contains(ObjectIdentifier(window)) else { continue }
      let group = (window.tabGroup?.windows ?? [window]).filter { controller(for: $0) != nil }
      seen.formUnion(group.map(ObjectIdentifier.init))
      let selected = window.tabGroup?.selectedWindow ?? window
      saved.append(
        SessionWindow(
          frame: window.frameDescriptor,
          tabs: group.compactMap { controller(for: $0)?.sessionTab },
          selected: UInt32(group.firstIndex { $0 === selected } ?? 0)
        )
      )
    }
    return saved
  }

  /// Back to front, so the frontmost window ends in front. A folder gone since opens its
  /// nearest existing parent.
  func restore(_ session: [SessionWindow]) {
    for saved in session.reversed() {
      let tabs = saved.tabs.map {
        makeWindow(at: Self.existingFolder($0.path), second: $0.second.map(Self.existingFolder))
      }
      guard let first = tabs.first, let window = first.window else { continue }
      if !saved.frame.isEmpty { window.setFrame(from: saved.frame) }
      first.showWindow(nil)
      var previous = window
      for tab in tabs.dropFirst() {
        guard let tabWindow = tab.window else { continue }
        previous.addTabbedWindow(tabWindow, ordered: .above)
        previous = tabWindow
      }
      let selected = tabs[min(Int(saved.selected), tabs.count - 1)]
      selected.showWindow(nil)
    }
  }

  static func existingFolder(_ path: String) -> String {
    var dir = path
    var isDirectory: ObjCBool = false
    while dir != "/"
      && !(FileManager.default.fileExists(atPath: dir, isDirectory: &isDirectory) && isDirectory.boolValue)
    {
      dir = (dir as NSString).deletingLastPathComponent
    }
    return dir
  }
}
