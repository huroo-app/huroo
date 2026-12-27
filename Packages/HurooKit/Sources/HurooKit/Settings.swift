import AppKit
import ServiceManagement

/// Whether Huroo opens at login, through SMAppService: no helper app, and macOS tells the user.
enum LoginItem {
  static var isEnabled: Bool { SMAppService.mainApp.status == .enabled }
  /// Turned on, but waiting for the user's approval in System Settings.
  static var needsApproval: Bool { SMAppService.mainApp.status == .requiresApproval }

  static func set(_ on: Bool) throws {
    if on {
      try SMAppService.mainApp.register()
    } else {
      try SMAppService.mainApp.unregister()
    }
  }
}

/// Huroo > Settings…: Quick Open's shortcut, and opening at login.
final class SettingsWindowController: NSWindowController, NSWindowDelegate {
  private let quickOpen = NSButton(checkboxWithTitle: "", target: nil, action: nil)
  let recorder = ShortcutRecorder()
  private let shortcutNote = NSTextField(labelWithString: "")
  private let login = NSButton(checkboxWithTitle: "", target: nil, action: nil)
  private let loginNote = NSTextField(labelWithString: "")
  private unowned let app: AppController

  init(app: AppController) {
    self.app = app
    let window = NSWindow(
      contentRect: NSRect(x: 0, y: 0, width: 460, height: 180), styleMask: [.titled, .closable],
      backing: .buffered, defer: true)
    window.title = String(localized: "Settings", bundle: .module)
    window.isReleasedWhenClosed = false
    super.init(window: window)
    window.delegate = self
    layout(in: window)
    refresh()
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) { fatalError() }

  private func layout(in window: NSWindow) {
    quickOpen.title = String(localized: "Open Quick Open with", bundle: .module)
    quickOpen.identifier = NSUserInterfaceItemIdentifier("quickOpenEnabled")
    quickOpen.target = self
    quickOpen.action = #selector(toggleQuickOpen)
    recorder.identifier = NSUserInterfaceItemIdentifier("quickOpenShortcut")
    recorder.didRecord = { [weak self] shortcut in self?.record(shortcut) }
    recorder.didStartRecording = { [weak self] recording in self?.app.suspendQuickOpenShortcut(recording) }
    for note in [shortcutNote, loginNote] {
      note.font = .systemFont(ofSize: NSFont.smallSystemFontSize)
      note.textColor = .secondaryLabelColor
      note.lineBreakMode = .byWordWrapping
      note.maximumNumberOfLines = 2
      note.preferredMaxLayoutWidth = 380
    }
    login.title = String(localized: "Open Huroo at login", bundle: .module)
    login.identifier = NSUserInterfaceItemIdentifier("openAtLogin")
    login.target = self
    login.action = #selector(toggleLogin)

    let shortcutRow = NSStackView(views: [quickOpen, recorder])
    shortcutRow.spacing = 8
    let stack = NSStackView(views: [shortcutRow, shortcutNote, login, loginNote])
    stack.orientation = .vertical
    stack.alignment = .leading
    stack.spacing = 8
    stack.setCustomSpacing(20, after: shortcutNote)
    stack.edgeInsets = NSEdgeInsets(top: 24, left: 28, bottom: 24, right: 28)
    window.contentView = stack
  }

  func show() {
    refresh()
    if window?.isVisible != true { window?.center() }
    showWindow(nil)
    NSApp.activate()
  }

  /// What the app holds now: the shortcut, whether another app took it, the login item.
  func refresh() {
    let shortcut = app.quickOpenShortcut
    quickOpen.state = shortcut == nil ? .off : .on
    recorder.shortcut = shortcut ?? .quickOpenDefault
    recorder.isEnabled = shortcut != nil
    shortcutNote.stringValue =
      shortcut != nil && app.quickOpenHotKey == nil
      ? String(localized: "Another app uses this shortcut: choose another one.", bundle: .module)
      : String(localized: "Finds files and folders from any app.", bundle: .module)
    shortcutNote.textColor = shortcut != nil && app.quickOpenHotKey == nil ? .systemRed : .secondaryLabelColor
    login.state = LoginItem.isEnabled || LoginItem.needsApproval ? .on : .off
    loginNote.stringValue =
      LoginItem.needsApproval
      ? String(localized: "Allow Huroo in System Settings > General > Login Items.", bundle: .module)
      : String(localized: "Huroo keeps running without windows, so that Quick Open is always ready.", bundle: .module)
  }

  @objc private func toggleQuickOpen() {
    app.setQuickOpenShortcut(quickOpen.state == .on ? recorder.shortcut : nil)
    refresh()
  }

  private func record(_ shortcut: Shortcut) {
    app.setQuickOpenShortcut(shortcut)
    refresh()
  }

  @objc private func toggleLogin() {
    do {
      try LoginItem.set(login.state == .on)
    } catch {
      log.error("cannot change the login item: \(error.localizedDescription, privacy: .public)")
    }
    refresh()
  }

  func windowDidBecomeKey(_ notification: Notification) { refresh() }
}

/// A button showing a shortcut: clicked, it records the next key typed with ⌘, ⌥ or ⌃.
/// Escape gives up.
final class ShortcutRecorder: NSButton {
  var shortcut = Shortcut.quickOpenDefault {
    didSet { updateTitle() }
  }
  var didRecord: ((Shortcut) -> Void)?
  /// The app's own shortcut must not fire while one is typed here.
  var didStartRecording: ((Bool) -> Void)?
  private(set) var recording = false {
    didSet {
      updateTitle()
      if recording != oldValue { didStartRecording?(recording) }
    }
  }

  init() {
    super.init(frame: .zero)
    bezelStyle = .push
    setButtonType(.momentaryPushIn)
    target = self
    action = #selector(startRecording)
    widthAnchor.constraint(greaterThanOrEqualToConstant: 130).isActive = true
    updateTitle()
  }

  @available(*, unavailable)
  required init?(coder: NSCoder) { fatalError() }

  override var acceptsFirstResponder: Bool { true }

  @objc func startRecording() {
    recording = true
    window?.makeFirstResponder(self)
  }

  override func resignFirstResponder() -> Bool {
    recording = false
    return super.resignFirstResponder()
  }

  override func performKeyEquivalent(with event: NSEvent) -> Bool {
    guard recording, window?.firstResponder === self else { return super.performKeyEquivalent(with: event) }
    take(event)
    return true
  }

  override func keyDown(with event: NSEvent) {
    guard recording else { return super.keyDown(with: event) }
    take(event)
  }

  /// A key typed while recording; the recorder stays focused on a refused one.
  func take(_ event: NSEvent) {
    if event.keyCode == KeyCode.escape {
      recording = false
      return
    }
    guard let typed = Shortcut(event: event) else {
      NSSound.beep()
      return
    }
    recording = false
    shortcut = typed
    didRecord?(typed)
  }

  private func updateTitle() {
    title = recording ? String(localized: "Type a Shortcut…", bundle: .module) : shortcut.display
  }
}
