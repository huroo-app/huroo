import Foundation
import HurooCore

/// What the app was launched with: environment variables for development and benchmarks.
public struct LaunchOptions: Sendable {
  /// `HUROO_DIR`: the only folder to open. Without it, the windows of last time open again, or home.
  public var directory: String?
  /// `HUROO_BENCH=1` scrolls and sorts by itself, prints timings and quits; `HUROO_BENCH=sort` only sorts.
  public var bench: Bench.Mode?
  /// `HUROO_SNAPSHOT=<png>` captures the window once it settled, then quits.
  public var snapshot: String?
  /// `HUROO_SEARCH=<query>` types a search once the folder is open: with `HUROO_BENCH`, times
  /// the walk and each keystroke; with `HUROO_SNAPSHOT`, captures the results.
  public var search: String?
  /// Where folder sorts, visits and windows are remembered; nil remembers nothing past this run.
  /// `HUROO_STATE=<file>` puts it elsewhere, `HUROO_STATE=memory` keeps nothing.
  public var stateFile: String?
  /// `HUROO_CONTROL=<socket>`, Debug builds only: `scripts/huroo` drives the app through it.
  public var control: String?
  /// Whether name searches go through the index of the home folder. `HUROO_INDEX=0` or `1`;
  /// by default, off for benchmarks and snapshots without a search.
  public var index: Bool

  public init(
    directory: String? = nil,
    bench: Bench.Mode? = nil,
    snapshot: String? = nil,
    search: String? = nil,
    stateFile: String? = nil,
    control: String? = nil,
    index: Bool = false
  ) {
    self.directory = directory
    self.bench = bench
    self.snapshot = snapshot
    self.search = search
    self.stateFile = stateFile
    self.control = control
    self.index = index
  }

  public static func fromEnvironment() -> LaunchOptions {
    let env = ProcessInfo.processInfo.environment
    let bench = env["HUROO_BENCH"].map { $0 == "sort" ? Bench.Mode.sortsOnly : .scrollAndSort }
    let snapshot = env["HUROO_SNAPSHOT"]
    // Benchmarks and snapshots sort on their own: they must not change what the user's folders remember.
    let stateFile: String? =
      switch env["HUROO_STATE"] {
      case "memory": nil
      case let file?: file
      case nil where bench != nil || snapshot != nil: nil
      case nil:
        URL.applicationSupportDirectory.appending(
          components: Bundle.main.bundleIdentifier ?? "app.huroo", "state.sqlite"
        )
        .path
      }
    return LaunchOptions(
      directory: env["HUROO_DIR"],
      bench: bench,
      snapshot: snapshot,
      search: env["HUROO_SEARCH"],
      stateFile: stateFile,
      control: env["HUROO_CONTROL"],
      index: env["HUROO_INDEX"].map { $0 != "0" } ?? ((bench == nil && snapshot == nil) || env["HUROO_SEARCH"] != nil)
    )
  }
}

extension LaunchOptions {
  /// The index is saved next to the state, and only with it.
  var indexFile: String? {
    stateFile.map { (($0 as NSString).deletingLastPathComponent as NSString).appendingPathComponent("index.bin") }
  }

  /// The state file, or a store that forgets on quit when there is none or it can't be opened.
  func openStore() -> Store {
    if let stateFile {
      do {
        try FileManager.default.createDirectory(
          atPath: (stateFile as NSString).deletingLastPathComponent,
          withIntermediateDirectories: true
        )
        return try Store.open(path: stateFile)
      } catch {
        log.error("cannot open \(stateFile, privacy: .public): \(FileOperations.message(error), privacy: .public)")
      }
    }
    do {
      return try Store.inMemory()
    } catch {
      fatalError("cannot create an in-memory store: \(error)")
    }
  }
}
