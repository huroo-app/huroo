// swift-tools-version: 6.2
import PackageDescription

let concurrency: [SwiftSetting] = [
  .enableUpcomingFeature("NonisolatedNonsendingByDefault"),
  .enableUpcomingFeature("InferIsolatedConformances"),
]

// UI-facing targets run on the main actor by default, like the app target.
let mainActorByDefault: [SwiftSetting] = concurrency + [.defaultIsolation(MainActor.self)]

let package = Package(
  name: "HurooKit",
  defaultLocalization: "en",
  platforms: [.macOS(.v15)],
  products: [
    .library(name: "HurooKit", targets: ["HurooKit"])
  ],
  targets: [
    // huroo-core's static library and C header, built by scripts/build-core.sh.
    .binaryTarget(name: "HurooFFI", path: "HurooFFI.xcframework"),
    // UniFFI's generated Swift bindings over HurooFFI, also written by scripts/build-core.sh.
    .target(
      name: "HurooCore",
      dependencies: ["HurooFFI"],
      swiftSettings: concurrency,
      // huroo-core's store uses the system SQLite.
      linkerSettings: [.linkedLibrary("sqlite3")]
    ),
    .target(
      name: "HurooKit",
      dependencies: ["HurooCore"],
      resources: [.process("Localizable.xcstrings")],
      swiftSettings: mainActorByDefault
    ),
    .testTarget(
      name: "HurooKitTests",
      dependencies: ["HurooKit", "HurooCore"],
      swiftSettings: mainActorByDefault
    ),
  ]
)
