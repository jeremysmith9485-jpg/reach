#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

if [ -z "${ANDROID_NDK_HOME:-}" ] && [ -n "${ANDROID_NDK_LATEST_HOME:-}" ]; then
  export ANDROID_NDK_HOME="$ANDROID_NDK_LATEST_HOME"
fi

echo "Building reach-android (arm64-v8a) via cargo-ndk..."
mkdir -p android/app/src/main/jniLibs/arm64-v8a
cargo ndk -t arm64-v8a -P 29 -o android/app/src/main/jniLibs build --release -p reach-android

# cargo-ndk copies any transitive cdylib artifacts; keep only libreach_android.so.
find android/app/src/main/jniLibs/arm64-v8a -maxdepth 1 -name '*.so' ! -name 'libreach_android.so' -delete

echo "Generating UniFFI Kotlin bindings..."
cargo run -p reach-android --features bindgen --bin uniffi-bindgen -- \
  generate \
  --library android/app/src/main/jniLibs/arm64-v8a/libreach_android.so \
  --language kotlin \
  --out-dir android/app/src/main/java

STRIP_BIN="${ANDROID_NDK_HOME:-}/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-strip"
if [ -x "$STRIP_BIN" ]; then
  echo "Stripping debug symbols from libreach_android.so..."
  "$STRIP_BIN" --strip-unneeded android/app/src/main/jniLibs/arm64-v8a/libreach_android.so
fi

echo "Done: JNI lib + Kotlin bindings generated."
