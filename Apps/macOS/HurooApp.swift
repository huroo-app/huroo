import AppKit
import HurooKit
import Sparkle

@main
enum HurooApp {
  static func main() {
    let app = NSApplication.shared
    let options = LaunchOptions.fromEnvironment()
    // NSApplication holds its delegate weakly.
    let controller = AppController(options: options)
    let updater = makeUpdater(options)
    if let updater {
      controller.checkForUpdates = (updater, #selector(SPUStandardUpdaterController.checkForUpdates(_:)))
    }
    app.delegate = controller
    withExtendedLifetime((controller, updater)) { app.run() }
  }

  /// Release builds only: a Debug build (app.huroo.dev) must never replace itself with a release.
  /// Benchmarks and snapshots quit on their own and must not be interrupted.
  private static func makeUpdater(_ options: LaunchOptions) -> SPUStandardUpdaterController? {
    #if DEBUG
      return nil
    #else
      guard options.bench == nil, options.snapshot == nil else { return nil }
      return SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: nil, userDriverDelegate: nil)
    #endif
  }
}
