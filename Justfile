set shell := ["bash", "-euo", "pipefail", "-c"]

swift_dirs := "Apps Packages/HurooKit/Sources/HurooKit Packages/HurooKit/Tests"
xcodebuild := "xcodebuild -project Huroo.xcodeproj -destination 'platform=macOS' -derivedDataPath build/DerivedData"

# List the recipes.
default:
    @just --list

# What CI checks: Rust, then Swift and the app.
check: rust swift build

# Rust formatting, lints and tests.
rust:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

# Swift formatting, then HurooKit's tests without the Xcode project.
swift: core
    swift format lint --strict --recursive --parallel {{ swift_dirs }}
    swift test --package-path Packages/HurooKit

# Format Rust and Swift in place.
fmt:
    cargo fmt --all
    swift format format --in-place --recursive --parallel {{ swift_dirs }}

# Build huroo-ffi and generate its Swift bindings.
core:
    scripts/build-core.sh

# Generate Huroo.xcodeproj from project.yml.
project: core
    xcodegen generate

# Build the app; extra arguments go to xcodebuild (-configuration Release, CODE_SIGNING_ALLOWED=NO...).
build *args: project
    {{ xcodebuild }} -scheme Huroo {{ args }} build | xcbeautify

# HurooKit's tests through the Huroo scheme.
test: project
    {{ xcodebuild }} -scheme Huroo test | xcbeautify

# UI tests: real clicks, needs macOS Automation Mode and takes over the mouse.
ui-test: project
    {{ xcodebuild }} -scheme HurooUITests test | xcbeautify

# Build and open the Debug app in the background: just run HUROO_STATE=memory, then scripts/huroo state.
run *args:
    scripts/run.sh {{ args }}

# Scroll and sort timings of a Release build on a folder.
bench dir: (build "-configuration" "Release")
    HUROO_DIR="{{ dir }}" HUROO_BENCH=1 build/DerivedData/Build/Products/Release/Huroo.app/Contents/MacOS/Huroo

# huroo.app: typecheck and build what CI builds (website/dist).
website:
    cd website && pnpm install --frozen-lockfile && pnpm typecheck && pnpm build

# Signed, notarized DMG and appcast; --publish creates the GitHub release.
release *args:
    scripts/release.sh {{ args }}
