import AppKit
import HurooCore
import Testing

@testable import HurooKit

struct FileIndexerTests {
  /// A folder with a protected `Documents` in it, and the browser and index over it.
  private func setUp() async throws -> (TempFolder, FileIndexer, BrowserController) {
    let folder = try TempFolder(
      files: ["notes.txt": 1], folders: ["Documents", "inner", "inner/deeper", "inner/node_modules"])
    for file in ["Documents/report.txt", "inner/deeper/report.pdf", "inner/node_modules/report.js"] {
      try Data().write(to: URL(fileURLWithPath: folder.path + "/" + file))
    }
    let store = try Store.inMemory()
    let indexer = FileIndexer(
      store: store, snapshot: nil, roots: [folder.path], protectedFolders: [folder.path + "/Documents"],
      mediaFolders: [], fullDiskAccess: false)
    indexer.start()
    await indexer.ready()
    let browser = BrowserController(
      options: LaunchOptions(directory: folder.path), store: store, indexer: indexer)
    _ = browser.view
    return (folder, indexer, browser)
  }

  private func names(_ browser: BrowserController) -> [String] {
    (0..<browser.table.numberOfRows).compactMap { browser.row($0)?.name }
  }

  @Test func searchesThroughTheIndexWhereItCoversTheFolder() async throws {
    let (folder, indexer, browser) = try await setUp()
    #expect(indexer.searching(folder.path + "/inner").index != nil)
    #expect(indexer.searching(folder.path + "/inner/node_modules").index == nil)

    await browser.navigate(to: folder.path + "/inner")
    await browser.setSearchQuery("report")

    #expect(browser.search?.index != nil && browser.search?.core == nil)
    // Build folders are left out of the index.
    #expect(names(browser) == ["report.pdf"])
  }

  @Test func leavesOutAProtectedFolderNotOpenedYet() async throws {
    let (folder, indexer, browser) = try await setUp()
    await browser.navigate(to: folder.path)
    await browser.setSearchQuery("report")

    // Reading Documents would make macOS ask.
    #expect(browser.search?.index != nil && browser.search?.skipped == [folder.path + "/Documents"])
    #expect(names(browser) == ["report.pdf"])
    #expect(browser.statusLabel.stringValue.contains("Documents"))
    #expect(!browser.searchSkippedButton.isHidden)
    #expect(indexer.closed == [folder.path + "/Documents"])
  }

  @Test func walksAroundAProtectedFolderToo() async throws {
    let (folder, indexer, browser) = try await setUp()
    await browser.navigate(to: folder.path)
    browser.toggleHiddenFiles()
    await browser.setSearchQuery("report")

    #expect(browser.search?.core != nil && browser.search?.skipped == [folder.path + "/Documents"])
    try await until { browser.search?.isDone == true }
    await browser.refreshResults()
    #expect(Set(names(browser)) == ["report.pdf", "report.js"])
    #expect(indexer.closed == [folder.path + "/Documents"])
  }

  @Test func entersAProtectedFolderOnceOpened() async throws {
    let (folder, indexer, browser) = try await setUp()
    #expect(indexer.searching(folder.path).skipped == [folder.path + "/Documents"])

    await browser.navigate(to: folder.path + "/Documents")

    #expect(indexer.closed.isEmpty)
    #expect(try browser.store.askedFolders(protected: [folder.path + "/Documents"]) == [folder.path + "/Documents"])
    try await until { indexer.index?.covers(folder: folder.path) == true }
    #expect(indexer.searching(folder.path).index != nil)
  }

  @Test func entersAProtectedFolderOnceTheUserAskedToSearchIt() async throws {
    let (folder, indexer, browser) = try await setUp()
    await browser.navigate(to: folder.path)
    await browser.setSearchQuery("report")

    browser.searchSkippedFolders(nil)

    try await until { browser.search?.core != nil && browser.search?.skipped == [] }
    try await until { names(browser).contains("report.txt") }
    try await until { indexer.closed.isEmpty }
    try await until { indexer.index?.covers(folder: folder.path) == true }
  }

  @Test func keepsMusicClosedEvenWithFullDiskAccess() async throws {
    let folder = try TempFolder(files: [:], folders: ["Documents", "Music", "Music/Music"])
    try Data().write(to: URL(fileURLWithPath: folder.path + "/Music/Music/song.m4a"))
    let music = folder.path + "/Music"
    let indexer = FileIndexer(
      store: try Store.inMemory(), snapshot: nil, roots: [folder.path],
      protectedFolders: [folder.path + "/Documents"], mediaFolders: [music], fullDiskAccess: true)
    indexer.start()
    await indexer.ready()

    // Full Disk Access opens Documents, not what macOS guards with Apple Music access.
    #expect(indexer.closed == [music])
    #expect(indexer.index?.closedUnder(folder: folder.path) == [music])
    #expect(indexer.searching(folder.path).skipped == [music])
  }

  @Test func namesTheClosedFoldersThatExist() throws {
    let folder = try TempFolder(files: [:], folders: ["Desktop", "Music"])
    let names = FileIndexer.names(of: [folder.path + "/Desktop", folder.path + "/Downloads", folder.path + "/Music"])
    #expect(names == ["Desktop", "Music"])
  }
}
