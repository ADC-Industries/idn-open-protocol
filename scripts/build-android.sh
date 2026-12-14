#!/bin/bash
# The IDN display library for Android (media/idn-android) as an AAR, and its test app:
#
#   scripts/build-android.sh            → target/android/idn-android-VER.aar
#                                          target/android/idn-android-demo-VER.apk
#
# The AAR: the Kotlin API (org.idn.android.IdnDisplay) and libidn_android.so for arm64-v8a,
# armeabi-v7a (TV devices running 32-bit Android) and x86_64 (the emulator). An app adds it
# as a local file (`implementation(files("libs/idn-android-VER.aar"))`); it needs Kotlin's
# standard library, which a Kotlin app has. Never published to Maven.
#
# The test app (not a product) shows a source full screen and is driven from adb (its
# DemoActivity.kt says how); it is signed with a debug key made here.
#
# The minimum Android API is said once, in the library's manifest (android/AndroidManifest.xml,
# `minSdkVersion`): this script reads it there for the platform it compiles against, d8's
# and the test app's minimum and target (the test app's manifest has no `uses-sdk`).
#
# Tools (build-kit/android, see env.sh): the NDK, a JDK, the Kotlin compiler and the SDK's
# platform and build-tools of that API level. Run under the heavy-build lock
# (scripts/lock.sh): package.sh holds it (IDN_HEAVY_LOCK_HELD=1), else it takes it itself.
set -euo pipefail
IMPL="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="$(cd "$IMPL/.." && pwd)"
K="$ROOT/build-kit/android"
# shellcheck source=/dev/null
source "$K/env.sh"
export JAVA_HOME="$K/jdk"
export PATH="$JAVA_HOME/bin:$PATH"
A="$IMPL/media/idn-android/android"
MIN_API="$(sed -n 's/.*android:minSdkVersion="\([0-9]*\)".*/\1/p' "$A/AndroidManifest.xml" | head -1)"
[ -n "$MIN_API" ] || { echo "build-android: no minSdkVersion in $A/AndroidManifest.xml" >&2; exit 1; }
# (The NDK's compilers, as env.sh names them, `…-linux-android<API>-clang`: said if another.)
for lvl in $(env | grep -oE 'android(eabi)?[0-9]+-clang' | grep -oE '[0-9]+' | sort -u); do
  [ "$lvl" = "$MIN_API" ] || echo "build-android: the NDK's compilers are for API $lvl, the manifest says $MIN_API" >&2
done
SDK="$K/sdk"
BT="$SDK/build-tools/$MIN_API.0.0"
AJAR="$SDK/platforms/android-$MIN_API/android.jar"
KC="$K/kotlinc/bin/kotlinc"
STDLIB="$K/kotlinc/lib/kotlin-stdlib.jar"
for f in "$AJAR" "$BT/d8" "$KC" "$JAVA_HOME/bin/jar"; do
  [ -e "$f" ] || { echo "build-android: missing $f (build-kit/android)" >&2; exit 1; }
done
VER="$("$IMPL/scripts/workspace-version.sh")"
OUT="${ANDROID_OUT:-$IMPL/target/android}"
W="$OUT/work"
# The lock before anything in OUT is touched (another run may be using it).
# shellcheck source=lock.sh
source "$IMPL/scripts/lock.sh"
heavy_lock build-android
# Its capped builds stop when this script is gone (scripts/dev/capped.sh).
export IDN_CAP_OWNER="${IDN_CAP_OWNER:+$IDN_CAP_OWNER }$$"
# This version's earlier AAR and test app go first: a build that fails leaves none to be
# taken for this one's.
AAR="$OUT/idn-android-$VER.aar"
APK="$OUT/idn-android-demo-$VER.apk"
rm -f "$AAR" "$APK"
rm -rf "$W" && mkdir -p "$W"

# ---- The native library, one per ABI (stripped: symbols stay in target/).
CAP="${IDN_CAP:-$IMPL/scripts/dev/capped.sh}"
STRIP="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-strip"
for pair in aarch64-linux-android:arm64-v8a armv7-linux-androideabi:armeabi-v7a x86_64-linux-android:x86_64; do
  triple="${pair%%:*}" abi="${pair##*:}"
  echo "build-android: $abi"
  IDN_BUILD="${IDN_BUILD:-dev}" "$CAP" android-$abi 16G 8 build --release --target "$triple" -p idn-android 2>&1 \
    | grep -E "^error|cargo exit" | sed -n '1,5p'
  so="$IMPL/target/$triple/release/libidn_android.so"
  [ -f "$so" ] || { echo "build-android: no $so" >&2; exit 1; }
  mkdir -p "$W/aar/jni/$abi" "$W/apk/lib/$abi"
  "$STRIP" --strip-unneeded -o "$W/aar/jni/$abi/libidn_android.so" "$so"
  # 64-bit: every segment aligned to 16 KB (.cargo/config.toml), for 16 KB-page devices.
  if [ "$abi" != armeabi-v7a ] && "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-readelf" -lW \
      "$W/aar/jni/$abi/libidn_android.so" | awk '$1 == "LOAD" { print $NF }' | grep -qv '^0x4000$'; then
    echo "build-android: $abi: a segment not aligned to 16 KB" >&2
    exit 1
  fi
  cp "$W/aar/jni/$abi/libidn_android.so" "$W/apk/lib/$abi/"
done

# ---- The Kotlin API.
"$KC" -nowarn -jvm-target 1.8 -no-reflect -classpath "$AJAR" -d "$W/classes" \
  "$A"/src/org/idn/android/*.kt
"$JAVA_HOME/bin/jar" cf "$W/aar/classes.jar" -C "$W/classes" .
cp "$A/AndroidManifest.xml" "$W/aar/"
: > "$W/aar/R.txt"
# (An app that shrinks its code keeps the native methods' class as it is.)
printf '%s\n' '-keep class org.idn.android.** { *; }' > "$W/aar/proguard.txt"
(cd "$W/aar" && zip -q -r -X "$AAR" AndroidManifest.xml classes.jar R.txt proguard.txt jni)

# ---- The test app.
D="$A/demo"
"$KC" -nowarn -jvm-target 1.8 -no-reflect -classpath "$AJAR:$W/aar/classes.jar" -d "$W/demo-classes" \
  "$D"/src/org/idn/android/demo/*.kt
mkdir -p "$W/dex"
# (d8 notes, as "Info", every class of Kotlin 2's standard library whose metadata it
# can't read: only shrinking needs it. Its errors are shown.)
if ! "$BT/d8" --release --min-api "$MIN_API" --lib "$AJAR" --output "$W/dex" \
  $(find "$W/demo-classes" -name '*.class') "$W/aar/classes.jar" "$STDLIB" > "$W/d8.log" 2>&1; then
  grep -E "^Error|Exception" "$W/d8.log" | grep -v "^Info" | head -20 >&2
  exit 1
fi
"$BT/aapt2" link -o "$W/base.apk" --manifest "$D/AndroidManifest.xml" -I "$AJAR" \
  --min-sdk-version "$MIN_API" --target-sdk-version "$MIN_API" --version-name "$VER" --version-code 1
cp "$W/dex/classes.dex" "$W/apk/"
(cd "$W/apk" && zip -q -r -X "$W/base.apk" classes.dex lib)
"$BT/zipalign" -p -f 4 "$W/base.apk" "$W/aligned.apk"
KS="$K/debug.keystore"
if [ ! -f "$KS" ]; then
  "$JAVA_HOME/bin/keytool" -genkeypair -keystore "$KS" -storepass android -keypass android \
    -alias idn-debug -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=IDN test app" >/dev/null 2>&1
fi
"$BT/apksigner" sign --ks "$KS" --ks-pass pass:android --key-pass pass:android \
  --ks-key-alias idn-debug --out "$APK" "$W/aligned.apk"
rm -rf "$W"
echo "build-android: $AAR"
echo "build-android: $APK"
ls -l "$AAR" "$APK"
