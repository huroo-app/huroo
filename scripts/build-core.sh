#!/bin/sh
# Builds huroo-ffi as a static library and generates its Swift bindings into
# Packages/HurooKit (HurooFFI.xcframework + Sources/HurooCore/HurooFFI.swift).
# Runs as the Xcode scheme's pre-build action; outputs are only rewritten when
# they change, so an unchanged core costs no Swift rebuild.
set -eu
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

kit=Packages/HurooKit
gen=target/huroo-ffi-bindings

# Release builds of the app are universal; Debug ones only need this Mac's architecture.
if [ "${CONFIGURATION:-Debug}" = Release ]; then
  triples="aarch64-apple-darwin x86_64-apple-darwin"
else
  triples="$(uname -m | sed 's/arm64/aarch64/')-apple-darwin"
fi
libs=""
for triple in $triples; do
  cargo build --release --package huroo-ffi --lib --target "$triple" --quiet
  libs="$libs target/$triple/release/libhuroo_ffi.a"
done
lib=target/huroo-ffi/libhuroo_ffi.a
mkdir -p "$(dirname "$lib")"
# shellcheck disable=SC2086
lipo -create $libs -output "$lib.new"
cmp -s "$lib.new" "$lib" && rm "$lib.new" || mv "$lib.new" "$lib"

rm -rf "$gen" && mkdir -p "$gen/include"
cargo run --release --package huroo-ffi --features bindgen --bin uniffi-bindgen --quiet -- \
  generate --library "$lib" --language swift --out-dir "$gen" >/dev/null
mv "$gen/huroo_ffiFFI.h" "$gen/include/"
mv "$gen/huroo_ffiFFI.modulemap" "$gen/include/module.modulemap"

mkdir -p "$kit/Sources/HurooCore"
cmp -s "$gen/huroo_ffi.swift" "$kit/Sources/HurooCore/HurooFFI.swift" ||
  cp "$gen/huroo_ffi.swift" "$kit/Sources/HurooCore/HurooFFI.swift"

framework="$kit/HurooFFI.xcframework"
stamp="$framework/.source"
current="$(stat -f %m "$lib") $(cksum <"$gen/include/huroo_ffiFFI.h")"
if [ ! -f "$stamp" ] || [ "$(cat "$stamp")" != "$current" ]; then
  rm -rf "$framework"
  xcodebuild -quiet -create-xcframework -library "$lib" -headers "$gen/include" -output "$framework"
  echo "$current" >"$stamp"
fi
