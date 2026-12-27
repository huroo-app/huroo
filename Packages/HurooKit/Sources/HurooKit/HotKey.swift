import AppKit
import Carbon.HIToolbox

/// A key with modifiers, as a global shortcut takes it.
struct Shortcut: Equatable {
  var keyCode: UInt32
  var modifiers: NSEvent.ModifierFlags

  /// ⇧⌘Space; Huroo Dev takes ⌃⇧⌘Space, so that it never steals an installed Huroo's.
  static var quickOpenDefault: Shortcut {
    #if DEBUG
      Shortcut(keyCode: UInt32(kVK_Space), modifiers: [.control, .shift, .command])
    #else
      Shortcut(keyCode: UInt32(kVK_Space), modifiers: [.shift, .command])
    #endif
  }

  init(keyCode: UInt32, modifiers: NSEvent.ModifierFlags) {
    self.keyCode = keyCode
    self.modifiers = modifiers.intersection([.command, .option, .control, .shift])
  }

  /// A key typed in the shortcut recorder: it needs ⌘, ⌥ or ⌃, unless it is a function key.
  init?(event: NSEvent) {
    let shortcut = Shortcut(keyCode: UInt32(event.keyCode), modifiers: event.modifierFlags)
    guard
      !shortcut.modifiers.isDisjoint(with: [.command, .option, .control]) || Self.functionKeys[event.keyCode] != nil
    else { return nil }
    self = shortcut
  }

  /// "<key code> <modifier flags>", as the store keeps it.
  var stored: String { "\(keyCode) \(modifiers.rawValue)" }

  init?(stored: String) {
    let parts = stored.split(separator: " ").compactMap { UInt(String($0)) }
    guard parts.count == 2, let keyCode = UInt32(exactly: parts[0]) else { return nil }
    self.init(keyCode: keyCode, modifiers: NSEvent.ModifierFlags(rawValue: parts[1]))
  }

  var carbonModifiers: UInt32 {
    var flags = 0
    if modifiers.contains(.command) { flags |= cmdKey }
    if modifiers.contains(.option) { flags |= optionKey }
    if modifiers.contains(.control) { flags |= controlKey }
    if modifiers.contains(.shift) { flags |= shiftKey }
    return UInt32(flags)
  }

  /// "⇧⌘Space", in the order menus show modifiers.
  var display: String {
    var text = ""
    if modifiers.contains(.control) { text += "⌃" }
    if modifiers.contains(.option) { text += "⌥" }
    if modifiers.contains(.shift) { text += "⇧" }
    if modifiers.contains(.command) { text += "⌘" }
    return text + keyName
  }

  /// What a menu item takes as its key equivalent.
  var keyEquivalent: String {
    if keyCode == UInt32(kVK_Space) { return " " }
    if let function = Self.functionKeys[UInt16(keyCode)] { return String(UnicodeScalar(UInt16(function.1))!) }
    return Self.character(for: keyCode)?.lowercased() ?? ""
  }

  private var keyName: String {
    if let special = Self.specialKeys[UInt16(keyCode)] { return special }
    if let function = Self.functionKeys[UInt16(keyCode)] { return function.0 }
    return Self.character(for: keyCode)?.uppercased() ?? "#\(keyCode)"
  }

  private static let specialKeys: [UInt16: String] = [
    UInt16(kVK_Space): String(localized: "Space", bundle: .module),
    UInt16(kVK_Return): "↩", UInt16(kVK_Tab): "⇥", UInt16(kVK_Delete): "⌫", UInt16(kVK_ForwardDelete): "⌦",
    UInt16(kVK_Escape): "⎋", UInt16(kVK_LeftArrow): "←", UInt16(kVK_RightArrow): "→",
    UInt16(kVK_UpArrow): "↑", UInt16(kVK_DownArrow): "↓", UInt16(kVK_Home): "↖", UInt16(kVK_End): "↘",
    UInt16(kVK_PageUp): "⇞", UInt16(kVK_PageDown): "⇟",
  ]

  /// Function keys: their name and the character a menu item takes for them.
  private static let functionKeys: [UInt16: (String, Int)] = [
    UInt16(kVK_F1): ("F1", NSF1FunctionKey), UInt16(kVK_F2): ("F2", NSF2FunctionKey),
    UInt16(kVK_F3): ("F3", NSF3FunctionKey), UInt16(kVK_F4): ("F4", NSF4FunctionKey),
    UInt16(kVK_F5): ("F5", NSF5FunctionKey), UInt16(kVK_F6): ("F6", NSF6FunctionKey),
    UInt16(kVK_F7): ("F7", NSF7FunctionKey), UInt16(kVK_F8): ("F8", NSF8FunctionKey),
    UInt16(kVK_F9): ("F9", NSF9FunctionKey), UInt16(kVK_F10): ("F10", NSF10FunctionKey),
    UInt16(kVK_F11): ("F11", NSF11FunctionKey), UInt16(kVK_F12): ("F12", NSF12FunctionKey),
  ]

  /// The character `keyCode` types in the current keyboard layout, without modifiers.
  private static func character(for keyCode: UInt32) -> String? {
    guard let source = TISCopyCurrentKeyboardLayoutInputSource()?.takeRetainedValue(),
      let pointer = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData)
    else { return nil }
    let data = Unmanaged<CFData>.fromOpaque(pointer).takeUnretainedValue() as Data
    return data.withUnsafeBytes { bytes -> String? in
      guard let layout = bytes.bindMemory(to: UCKeyboardLayout.self).baseAddress else { return nil }
      var deadKeys: UInt32 = 0
      var length = 0
      var characters = [UniChar](repeating: 0, count: 4)
      let status = UCKeyTranslate(
        layout, UInt16(keyCode), UInt16(kUCKeyActionDisplay), 0, UInt32(LMGetKbdType()),
        OptionBits(kUCKeyTranslateNoDeadKeysBit), &deadKeys, characters.count, &length, &characters)
      guard status == noErr, length > 0 else { return nil }
      return String(utf16CodeUnits: characters, count: length)
    }
  }
}

/// A shortcut that works whichever app is in front, through Carbon's hot keys: unlike a key
/// event tap, it needs no permission from the user.
final class GlobalHotKey {
  let shortcut: Shortcut
  private let id: UInt32
  private var ref: EventHotKeyRef?
  private static var actions: [UInt32: () -> Void] = [:]
  private static var nextId: UInt32 = 1
  private static var handlerInstalled = false

  /// Nil when another app holds the same shortcut.
  init?(_ shortcut: Shortcut, action: @escaping () -> Void) {
    Self.installHandler()
    self.shortcut = shortcut
    id = Self.nextId
    Self.nextId += 1
    let hotKeyId = EventHotKeyID(signature: OSType(0x4875_726F), id: id)  // "Huro"
    let status = RegisterEventHotKey(
      shortcut.keyCode, shortcut.carbonModifiers, hotKeyId, GetApplicationEventTarget(), 0, &ref)
    guard status == noErr else { return nil }
    Self.actions[id] = action
  }

  func unregister() {
    if let ref { UnregisterEventHotKey(ref) }
    ref = nil
    Self.actions[id] = nil
  }

  private static func installHandler() {
    guard !handlerInstalled else { return }
    handlerInstalled = true
    var type = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
    InstallEventHandler(GetApplicationEventTarget(), hotKeyPressed, 1, &type, nil, nil)
  }

  fileprivate static func pressed(_ id: UInt32) {
    actions[id]?()
  }
}

/// Carbon calls it on the main thread.
nonisolated private func hotKeyPressed(_: EventHandlerCallRef?, event: EventRef?, _: UnsafeMutableRawPointer?)
  -> OSStatus
{
  var hotKeyId = EventHotKeyID()
  let status = GetEventParameter(
    event, EventParamName(kEventParamDirectObject), EventParamType(typeEventHotKeyID), nil,
    MemoryLayout<EventHotKeyID>.size, nil, &hotKeyId)
  guard status == noErr else { return status }
  let id = hotKeyId.id
  MainActor.assumeIsolated { GlobalHotKey.pressed(id) }
  return noErr
}
