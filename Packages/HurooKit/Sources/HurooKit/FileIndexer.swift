import Foundation
import HurooCore
import os

private nonisolated let indexLog = Logger(subsystem: "app.huroo", category: "index")

private nonisolated func describe(_ error: any Error) -> String {
  if case HurooError.Io(let message) = error { return message }
  return error.localizedDescription
}

/// The home folder held in memory, so that name searches under it match without walking. It is
/// read back from last time's snapshot, or built in the background, then FSEvents keep it up to
/// date; it is saved now and then and on quit.
///
/// macOS asks the user before an app reads Desktop, Documents or Downloads, or Music and Movies
/// (Apple Music access). The index never asks first: it keeps those folders as items without entering them
/// until Huroo read them once on the user's behalf (opening them, or a search walking them), so
/// that macOS already asked.
final class FileIndexer {
  /// What is indexed by default. The core leaves out ~/Library, build folders and hidden items.
  static var homeRoots: [String] { [AppController.home] }
  /// The folders under the roots that macOS protects, which Full Disk Access opens.
  static var homeProtectedFolders: [String] {
    ["Desktop", "Documents", "Downloads"].map { (AppController.home as NSString).appendingPathComponent($0) }
  }
  /// Listing these makes macOS ask for Apple Music access, which Full Disk Access doesn't give.
  static var homeMediaFolders: [String] {
    ["Music", "Movies"].map { (AppController.home as NSString).appendingPathComponent($0) }
  }
  /// How often changes are saved while the app runs.
  static let saveInterval = Duration.seconds(300)

  private let store: Store
  let roots: [String]
  /// Where the index is saved; nil keeps it in memory only.
  private let snapshot: String?
  /// The ready index; nil while the first one builds.
  private(set) var index: FileIndex?
  /// The protected folders the index doesn't enter yet.
  private(set) var closed: [String]
  private var building = false
  private var savedEventId: UInt64 = 0
  private var saving: Task<Void, Never>?
  private var readyWaiters: [CheckedContinuation<Void, Never>] = []

  init(
    store: Store,
    snapshot: String?,
    roots: [String] = homeRoots,
    protectedFolders: [String] = homeProtectedFolders,
    mediaFolders: [String] = homeMediaFolders,
    fullDiskAccess: Bool = hasFullDiskAccess()
  ) {
    self.store = store
    self.snapshot = snapshot
    self.roots = roots
    let folders = (fullDiskAccess ? [] : protectedFolders) + mediaFolders
    let asked = Set((try? store.askedFolders(protected: folders)) ?? [])
    closed = folders.filter { !asked.contains($0) }
  }

  /// The names to show for closed folders, of those that exist.
  static func names(of folders: [String]) -> [String] {
    folders.filter { FileManager.default.fileExists(atPath: $0) }.map { FileManager.default.displayName(atPath: $0) }
  }

  /// Reading the TCC database needs Full Disk Access, and never makes macOS ask.
  static func hasFullDiskAccess() -> Bool {
    FileHandle(forReadingAtPath: "/Library/Application Support/com.apple.TCC/TCC.db") != nil
  }

  /// Loads or builds the index, then saves it every few minutes.
  func start() {
    update()
    saving = Task { [weak self] in
      while !Task.isCancelled {
        try? await Task.sleep(for: Self.saveInterval)
        await self?.save()
      }
    }
  }

  /// What a search from `scope` showing no hidden items matches names against: the index when it
  /// holds what a walk would find there, minus build folders, and the protected folders under
  /// `scope` not read yet, which the search leaves out so that macOS doesn't ask.
  func searching(_ scope: String) -> (index: FileIndex?, skipped: [String]) {
    let prefix = scope == "/" ? "/" : scope + "/"
    let skipped = closed.filter { $0.hasPrefix(prefix) }
    // The index may still leave out a folder opened since: a walk then reads it.
    guard let index, let left = index.closedUnder(folder: scope), Set(left).isSubset(of: skipped) else {
      return (nil, skipped)
    }
    return (index, skipped)
  }

  /// Returns once an index is ready, or at once without one coming.
  func ready() async {
    guard index == nil, building else { return }
    await withCheckedContinuation { readyWaiters.append($0) }
  }

  /// Huroo read `dir`, or with `walked` everything under it but `skipped`: macOS asked about the
  /// protected folders that touched, which the index can now enter.
  func didRead(_ dir: String, walked: Bool, skipped: [String] = []) {
    let dir = (dir as NSString).standardizingPath
    let reached = closed.filter {
      dir == $0 || dir.hasPrefix($0 + "/")
        || (walked && $0.hasPrefix(dir == "/" ? "/" : dir + "/") && !skipped.contains($0))
    }
    guard !reached.isEmpty else { return }
    closed.removeAll { reached.contains($0) }
    for folder in reached {
      do {
        try store.addAskedFolder(dir: folder)
      } catch {
        log.error("cannot record an opened folder: \(FileOperations.message(error), privacy: .public)")
      }
    }
    update()
  }

  /// Saves now if anything changed since the last save.
  func save() async {
    guard let index, let snapshot, index.lastEventId() != savedEventId else { return }
    savedEventId = index.lastEventId()
    await Task.detached { Self.write(index, to: snapshot) }.value
  }

  /// On quit: a save takes a few milliseconds.
  func saveNow() {
    saving?.cancel()
    guard let index, let snapshot, index.lastEventId() != savedEventId else { return }
    savedEventId = index.lastEventId()
    Self.write(index, to: snapshot)
  }

  private nonisolated static func write(_ index: FileIndex, to snapshot: String) {
    do {
      try FileManager.default.createDirectory(
        atPath: (snapshot as NSString).deletingLastPathComponent, withIntermediateDirectories: true)
      let bytes = try index.save(path: snapshot)
      indexLog.info("saved the index: \(bytes) bytes")
    } catch {
      indexLog.error("cannot save the index: \(describe(error), privacy: .public)")
    }
  }

  /// Loads or builds an index of the roots with the folders closed now, and swaps it in once it
  /// caught up. The one in use serves searches meanwhile.
  private func update() {
    guard !building else { return }
    building = true
    let (roots, closed, snapshot) = (roots, closed, self.snapshot)
    let loadsSnapshot = index == nil
    Task {
      let started = ContinuousClock.now
      let made = await Task.detached {
        Self.make(roots: roots, closed: closed, snapshot: loadsSnapshot ? snapshot : nil)
      }
      .value
      building = false
      if let (index, loaded) = made {
        self.index = index
        indexLog.info(
          "index \(loaded ? "loaded" : "built", privacy: .public) in \(Format.ms(ContinuousClock.now - started), privacy: .public): \(index.items()) items, \(Format.size(index.heapSize()), privacy: .public)"
        )
        if loaded {
          savedEventId = index.lastEventId()
        } else {
          await save()
        }
      }
      for waiter in readyWaiters { waiter.resume() }
      readyWaiters.removeAll()
      // A folder opened meanwhile.
      if made != nil, self.closed != closed { update() }
    }
  }

  private nonisolated static func make(roots: [String], closed: [String], snapshot: String?) -> (FileIndex, Bool)? {
    var made: (FileIndex, Bool)?
    if let snapshot, FileManager.default.fileExists(atPath: snapshot) {
      do {
        made = (try FileIndex.load(path: snapshot, roots: roots, closed: closed), true)
      } catch {
        indexLog.info("index snapshot not used: \(describe(error), privacy: .public)")
      }
    }
    if made == nil {
      do {
        made = (try FileIndex.build(roots: roots, closed: closed), false)
      } catch {
        indexLog.error("cannot index: \(describe(error), privacy: .public)")
        return nil
      }
    }
    guard let made else { return nil }
    do {
      try made.0.watch()
      if !made.0.waitCaughtUp(timeoutMs: 60_000) { indexLog.error("the index is still catching up") }
    } catch {
      indexLog.error("cannot follow changes for the index: \(describe(error), privacy: .public)")
    }
    return made
  }
}
