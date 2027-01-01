#!/bin/bash
# Builds Brightwork for Android (arm64 phones and tablets): target/android/Brightwork.apk
# Needs: rustup target aarch64-linux-android, Java 17, Android SDK (platform 35, build-tools 35, NDK).
set -euo pipefail
cd "$(dirname "$0")/.."
export ANDROID_HOME="${ANDROID_HOME:-/opt/homebrew/share/android-commandlinetools}"
export JAVA_HOME="${JAVA_HOME:-/opt/homebrew/opt/openjdk@17}"
NDK="$(ls -d "$ANDROID_HOME"/ndk/* | sort -V | tail -1)"
BT="$ANDROID_HOME/build-tools/35.0.0"
TC="$(ls -d "$NDK"/toolchains/llvm/prebuilt/*/bin | head -1)"
export CC_aarch64_linux_android="$TC/aarch64-linux-android28-clang"
export AR_aarch64_linux_android="$TC/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TC/aarch64-linux-android28-clang"

cargo build --release --target aarch64-linux-android -p brightwork --lib

OUT=target/android; rm -rf "$OUT/stage" && mkdir -p "$OUT/stage/lib/arm64-v8a" "$OUT/res/mipmap-xxxhdpi"
python3 -I tools/make_icon.py "$OUT/res/mipmap-xxxhdpi/ic_launcher.png" 192
"$BT/aapt2" compile -o "$OUT/res.zip" --dir "$OUT/res"
"$BT/aapt2" link -o "$OUT/unsigned.apk" -I "$ANDROID_HOME/platforms/android-35/android.jar" \
    --manifest android/AndroidManifest.xml "$OUT/res.zip" --auto-add-overlay
"$TC/llvm-strip" -o "$OUT/stage/lib/arm64-v8a/libbrightwork_app.so" target/aarch64-linux-android/release/libbrightwork_app.so
(cd "$OUT/stage" && zip -q -0 -r ../unsigned.apk lib)
"$BT/zipalign" -f -p 4 "$OUT/unsigned.apk" "$OUT/aligned.apk"

# A local signing key (kept out of git). Android needs the same key for every update.
KS="${BRIGHTWORK_KEYSTORE:-$HOME/.android/brightwork.keystore}"
if [ ! -f "$KS" ]; then
    mkdir -p "$(dirname "$KS")"
    "$JAVA_HOME/bin/keytool" -genkeypair -keystore "$KS" -storepass brightwork -keypass brightwork -alias brightwork \
        -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Brightwork" >/dev/null
fi
"$BT/apksigner" sign --ks "$KS" --ks-pass pass:brightwork --ks-key-alias brightwork --out "$OUT/Brightwork.apk" "$OUT/aligned.apk"
ls -la "$OUT/Brightwork.apk"
