# huroo

## Layout

- `crates/huroo-core`: the UI-free core (listing with folders expanded inline, sorting, file operations, search by name and inside files, Go to Folder, folder sizes, the SQLite store), shared by every platform's UI.
- `crates/huroo-ffi`: its UniFFI surface for Swift. Listings stay in Rust and are immutable (a sort returns a new one sharing the entries), so the UI sorts off the main thread and pulls only the rows it shows.
- `Packages/HurooKit`: local package with the AppKit UI (`HurooKit`), the generated bindings (`HurooCore`), the core as a binary target (`HurooFFI`) and the tests (`HurooKitTests`, Swift Testing, also run by the Huroo scheme).
- `Apps/macOS`: thin app target: creates the `AppController` and, in Release builds only, Sparkle's updater.
- Quick Open (`QuickOpen.swift`): a panel called from any app by a global shortcut (`HotKey.swift`, Carbon hot keys: no permission), searching the whole file index through its own `IndexSearcher`, ranked like Go to Folder: how well items match, plus the frecency of what was opened (from Quick Open or the browser) and visited (`jump::boost`). It never activates Huroo except to show something in it. While its shortcut is on, Huroo keeps running without windows. Shortcut and login item live in Settings (`Settings.swift`).
- State lives in `~/Library/Application Support/<bundle id>/state.sqlite`, the file index of home next to it (`index.bin`). The index and searches never enter Desktop, Documents, Downloads, Music or Movies before Huroo read them once for the user (opened, or searched through the bottom bar's Search There Too), so macOS only asks when the user goes there: listing `~/Music` or `~/Movies` makes it ask for Apple Music access, even with Full Disk Access. For the same reason their icons never come from the folders themselves (`Icons.icon(forPath:)`). Check privacy prompts against an index built from scratch (fresh `HUROO_STATE`): one read back from a snapshot doesn't walk.
- `brand`: the logo and the app icon (`Apps/macOS/Huroo.icon`), all drawn by `brand/make.py`; usage in `brand/README.md`.
- `website`: huroo.app, Astro and Tailwind, its own pnpm project. The home page's demo searches a made-up folder (`demo-tree.ts`) with a port of the app's ranking (`fuzzy.ts`): keep it in step with `fuzzy.rs` and `search.rs`. The download link and the changelog come from GitHub's releases at build time, so redeploy the site after each release. Dev server: `portcall up website` (:5195). Deployed by `.github/workflows/website-deploy.yml` (Docker image, Dokploy).

## Rules

- `project.yml` is the source of truth for the Xcode project. `Huroo.xcodeproj` is generated and gitignored: run `xcodegen generate` after cloning, after every change to `project.yml` and after adding or removing a file under `Apps/`. Never edit the project in Xcode's UI.
- `scripts/build-core.sh` builds huroo-ffi and generates the Swift bindings (both gitignored). The Huroo scheme runs it before each build; run it by hand once after cloning, before `xcodegen generate`.
- Debug builds are `app.huroo.dev` ("Huroo Dev"): they never share defaults, state or privacy permissions with an installed Huroo, and never update themselves. Their Quick Open shortcut defaults to ⌃⇧⌘Space, so that they never take an installed Huroo's ⇧⌘Space. Hardened runtime, no App Sandbox.
- Swift 6 with `NonisolatedNonsendingByDefault` and `InferIsolatedConformances`; the app, `HurooKit` and its tests default to `MainActor`, `HurooCore` stays nonisolated.
- UI strings in English through `String(localized:bundle: .module)`; every new one gets its French in `Localizable.xcstrings`.
- The search matcher (`fuzzy.rs`) is our own fzf v1 port, chosen over nucleo and frizbee after a benchmark on 400k paths: same ranking as nucleo, better than frizbee on paths, no dependency.
- SQLite is the system library on macOS and Linux, bundled only on Windows: bundling it adds ~3 MB to the universal binary.
- Table performance: cells lay out by hand (Auto Layout in 100+ cells costs ~15 ms per reload), sorts and search results refill the realized rows instead of `reloadData`, nothing in a cell touches the disk. Budgets in Release: on 100k entries, scroll at 120 fps with no frame over 8.4 ms; on 400k items, a search keystroke under ~20 ms with the redraw. Measure with `HUROO_BENCH` before and after table or search changes.

## Checking changes in the app

Check every UI change in the running app, not only in unit tests:

- `scripts/run.sh [--no-build] [HUROO_VAR=value...]` builds the Debug app and opens it in the background (output in `build/run.log`); add `HUROO_STATE=memory` to leave the dev state untouched.
- `scripts/huroo <command>` drives it through a socket (Debug builds only, `Control.swift`): `state` (windows, tabs, sidebar, focus, Go to Folder, sheets, other windows as JSON), `rows`, `go`, `select`, `menu`, `key cmd+shift+g`, `type`, `press <button>`, `pick <item>`, `wait`, `size <width> <height>`, `appearance light|dark|system`, `index [query]`, `quickopen [query]`, `snapshot <png>`, `render <png> [title]`, `quit`. Add a command there when a check needs one.
- With the screen locked or asleep the app never becomes active: menus and shortcuts still reach the front window through the socket, `snapshot` captures nothing and `render` draws the window from the app instead, at 2x on any display, its materials without the blur. Without a title, `render` draws the key window, Quick Open's panel included.
- `HurooUITests` (its own scheme) clicks and types in the app with XCTest: double-click, tabs, Go to Folder, search, folders shown inline, Get Info. It needs macOS Automation Mode, takes over the mouse while it runs, and works with the screen locked.

## Dev servers

The website's dev server runs under portcall (`portcall.json`). Never start it yourself (no `pnpm dev`).

- `portcall status`: what runs, on which port. Check it before assuming a server is down.
- `portcall up website`: start it if it isn't running; it waits for the port and prints the log tail if the server crashes.
- `portcall restart website`: after changing config or dependencies.
- `portcall logs website --errors`, `--since 2m`, `-n 200`: its output.

## Releases

`scripts/release.sh` builds the version in `project.yml`: bump `MARKETING_VERSION` and `CURRENT_PROJECT_VERSION` (what Sparkle compares) for every release. It notarizes and staples the app and its DMG (laid out by dmgbuild through `uvx`, from `scripts/dmg`, whose background `scripts/dmg/make.py` draws), writes the appcast and leaves everything in `build/release/<version>`; `--publish` creates the GitHub release `v<version>` from a clean, pushed `HEAD`. It needs the notarytool profile `huroo-notary` and the Sparkle EdDSA key `huroo` in the keychain. Installed apps read `releases/latest/download/appcast.xml` of `huroo-app/huroo`.

Huroo Pro is sold through Polar: its license-key API is public, so the app holds no token, only the organization, benefit and checkout link in `Polar.swift` (Polar's sandbox in Debug builds). The website's checkout and portal links are in `website/src/lib/site.ts`. `release.sh` refuses to build when `SUPublicEDKey` in `Info.plist` isn't the public half of the keychain's `huroo` key. `release.sh` stamps the release date in `Info.plist` (`HurooReleaseDate`): a license unlocks Pro in the versions released within a year of its purchase.

## Launch environment

- `HUROO_DIR=<dir>`: opens only that folder instead of the windows of last time.
- `HUROO_BENCH=1`: scrolls 1200 frames, sorts by each key, prints `BENCH` lines and quits; `HUROO_BENCH=sort` only sorts, for Instruments.
- `HUROO_SEARCH=<query>`: types a search once the walk (or the index) is ready; with `HUROO_BENCH=1`, prints keystroke timings.
- `HUROO_SNAPSHOT=<png>`: captures the window and quits.
- `HUROO_STATE=<file>|memory`: another state file, or none. The file index is saved next to it (`index.bin`), and only with it.
- `HUROO_INDEX=0|1`: name searches under home through the file index (`FileIndexer.swift`), or always by walking. On by default, except for benchmarks and snapshots without `HUROO_SEARCH`.
- `HUROO_CONTROL=<socket>`: the control socket `scripts/run.sh` sets (Debug builds only).

Bench and snapshot runs use an in-memory store, so they never change what is remembered.

## Commands

`just` lists the recipes (`Justfile`); CI (`.github/workflows/ci.yml`) runs `just rust` on Linux, `just rust`, `just swift` and `just build` on macOS, and typechecks and builds the website. Run `just check` before handing a change over.

```bash
just check                         # what CI runs: Rust fmt, clippy, tests; Swift lint and tests; the app
just fmt                           # rustfmt and swift format, in place
just core && just project          # bindings, then Huroo.xcodeproj: once after cloning
just build [-configuration Release] [-allowProvisioningUpdates]
just test                          # HurooKit's tests through the Huroo scheme (`just swift` runs them without Xcode)
just ui-test                       # UI tests, real clicks
just run HUROO_STATE=memory && scripts/huroo state  # the Debug app, driven from the shell
just bench <dir>                   # Release build, HUROO_BENCH=1 on <dir>
just release [--publish]           # signed, notarized DMG and appcast
just website                       # typecheck and build huroo.app
cargo run --release -p huroo-core --example bench_list -- <dir>          # listing and sort timings
cargo run --release -p huroo-core --example bench_search -- <dir> [query,query...] [--contents]  # walk and query timings, top results
cargo run --release -p huroo-core --example bench_index -- <dir>[,<dir>...] [query,...] [--search | --compare | --all | --scope <dir> | --churn | --save <file> | --resume <file>]  # the whole-disk index against Search: build, memory, keystrokes, snapshot, catch-up
```

The Rust tests also run on Linux, where there are no packages (`.app` and the like are plain folders): keep macOS-only expectations behind `cfg!(target_os = "macos")`.
