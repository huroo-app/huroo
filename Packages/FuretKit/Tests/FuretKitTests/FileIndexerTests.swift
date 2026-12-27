import AppKit
import FuretCore
import Testing

@testable import FuretKit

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
      fullDiskAccess: false)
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
    #expect(indexer.covering(folder.path + "/inner") != nil)
    #expect(indexer.covering(folder.path + "/inner/node_modules") == nil)

    await browser.navigate(to: folder.path + "/inner")
    await browser.setSearchQuery("report")

    #expect(browser.search?.index != nil && browser.search?.core == nil)
    // Build folders are left out of the index.
    #expect(names(browser) == ["report.pdf"])
  }

  @Test func entersAProtectedFolderOnceOpened() async throws {
    let (folder, indexer, browser) = try await setUp()
    // It would read Documents: macOS would ask first.
    #expect(indexer.covering(folder.path) == nil)

    await browser.navigate(to: folder.path + "/Documents")

    #expect(indexer.closed.isEmpty)
    #expect(try browser.store.askedFolders(protected: [folder.path + "/Documents"]) == [folder.path + "/Documents"])
    try await until { indexer.covering(folder.path) != nil }
  }

  @Test func entersAProtectedFolderOnceASearchWalkedIt() async throws {
    let (folder, indexer, browser) = try await setUp()
    await browser.navigate(to: folder.path)
    await browser.setSearchQuery("report")
    #expect(browser.search?.core != nil)

    try await until { indexer.closed.isEmpty }
    try await until { indexer.covering(folder.path) != nil }
  }
}
