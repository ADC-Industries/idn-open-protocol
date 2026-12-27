#!/bin/bash
# IDN's Android libraries as AARs, each with its test app:
#
#   scripts/build-android.sh   → target/android/idn-android-VER.aar, idn-android-demo-VER.apk
#                                 target/android/idn-iem-VER.aar, idn-iem-demo-VER.apk
#
# - idn-android (media/idn-android): the display library, the Kotlin API
#   org.idn.android.IdnDisplay over libidn_android.so.
# - idn-iem (media/idn-iem-android): in-ear monitoring on a musician's phone, the Kotlin
#   API org.idn.iem.IdnIem and IdnIemTalkback over libidn_iem_android.so.
#
# Each AAR holds its native library for arm64-v8a, armeabi-v7a (32-bit devices) and x86_64
# (the emulator), and IDN's licences. An app adds it as a local file
# (`implementation(files("libs/idn-iem-VER.aar"))`); it needs Kotlin's standard library,
# which a Kotlin app has. Never published to Maven.
#
# The test apps (not products) are driven from adb (their DemoActivity.kt says how); they
# are signed with a debug key made here.
#
# The minimum Android API is said once, in the display library's manifest
# (media/idn-android/android/AndroidManifest.xml, `minSdkVersion`); the IEM library's says
# the same (checked here). This script reads it for the platform it compiles against, d8's
# and the test apps' minimum and target (the test apps' manifests have no `uses-sdk`).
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
# The lock before anything in OUT is touched (another run may be using it).
# shellcheck source=lock.sh
source "$IMPL/scripts/lock.sh"
heavy_lock build-android
# shellcheck source=remap.sh
source "$IMPL/scripts/remap.sh"
# Its capped builds stop when this script is gone (scripts/dev/capped.sh).
export IDN_CAP_OWNER="${IDN_CAP_OWNER:+$IDN_CAP_OWNER }$$"
CAP="${IDN_CAP:-$IMPL/scripts/dev/capped.sh}"
TC="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
KS="$K/debug.keystore"
if [ ! -f "$KS" ]; then
  "$JAVA_HOME/bin/keytool" -genkeypair -keystore "$KS" -storepass android -keypass android \
    -alias idn-debug -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=IDN test app" >/dev/null 2>&1
fi

# One library: `aar NAME CRATE LIB DIR PKG`: the crate's native library LIB (libLIB.so) for
# each ABI, the Kotlin API in DIR/src/PKG, the AAR NAME-VER.aar, and the test app from
# DIR/demo (its code in DIR/demo/src/PKG/demo).
aar() {
  local name="$1" crate="$2" lib="$3" dir="$4" pkg="$5"
  local aar="$OUT/$name-$VER.aar" apk="$OUT/$name-demo-$VER.apk" w="$OUT/work-$name"
  local api
  api="$(sed -n 's/.*android:minSdkVersion="\([0-9]*\)".*/\1/p' "$dir/AndroidManifest.xml" | head -1)"
  [ "$api" = "$MIN_API" ] || { echo "build-android: $name's minSdkVersion is ${api:-none}, not $MIN_API" >&2; exit 1; }
  # This version's earlier AAR and test app go first: a build that fails leaves none to be
  # taken for this one's.
  rm -f "$aar" "$apk"
  rm -rf "$w" && mkdir -p "$w"

  # ---- The native library, one per ABI (stripped: symbols stay in target/).
  for pair in aarch64-linux-android:arm64-v8a armv7-linux-androideabi:armeabi-v7a x86_64-linux-android:x86_64; do
    local triple="${pair%%:*}" abi="${pair##*:}"
    echo "build-android: $name $abi"
    local log
    log="$(IDN_BUILD="${IDN_BUILD:-dev}" remapped "$triple" "$CAP" "android-$name-$abi" 16G 8 build --release --target "$triple" -p "$crate" 2>&1)" || true
    # (A failed build may leave an older library in target/: its exit decides.)
    if ! grep -q "cargo exit 0" <<<"$log"; then
      grep -E "^error|cargo exit" <<<"$log" | sed -n '1,8p' >&2
      printf '%s\n' "$log" > "$OUT/$name-$abi.log"
      echo "build-android: $name $abi: the build failed; its full output: $OUT/$name-$abi.log" >&2
      exit 1
    fi
    local so="$IMPL/target/$triple/release/lib$lib.so"
    [ -f "$so" ] || { echo "build-android: no $so" >&2; exit 1; }
    mkdir -p "$w/aar/jni/$abi" "$w/apk/lib/$abi"
    "$TC/llvm-strip" --strip-unneeded -o "$w/aar/jni/$abi/lib$lib.so" "$so"
    # 64-bit: every segment aligned to 16 KB (.cargo/config.toml), for 16 KB-page devices.
    if [ "$abi" != armeabi-v7a ] && "$TC/llvm-readelf" -lW "$w/aar/jni/$abi/lib$lib.so" \
        | awk '$1 == "LOAD" { print $NF }' | grep -qv '^0x4000$'; then
      echo "build-android: $name $abi: a segment not aligned to 16 KB" >&2
      exit 1
    fi
    # None of this machine's paths in what is shipped (scripts/remap.sh): the lines of the
    # library with the home folder in them, counted.
    local home="${HOME%/}" held
    held="$(grep -c -a -F -- "$home/" "$w/aar/jni/$abi/lib$lib.so" || true)"
    echo "build-android: $name $abi: the home folder's path in it: $held"
    if [ "$held" != 0 ]; then
      grep -a -o -E "$home/[[:alnum:]_./@+-]*" "$w/aar/jni/$abi/lib$lib.so" | sort -u | sed -n '1,5p' >&2 || true
      echo "build-android: $name $abi: error: the library carries this machine's paths" >&2
      exit 1
    fi
    cp "$w/aar/jni/$abi/lib$lib.so" "$w/apk/lib/$abi/"
  done

  # ---- The Kotlin API.
  "$KC" -nowarn -jvm-target 1.8 -no-reflect -classpath "$AJAR" -d "$w/classes" "$dir"/src/"$pkg"/*.kt
  "$JAVA_HOME/bin/jar" cf "$w/aar/classes.jar" -C "$w/classes" .
  cp "$dir/AndroidManifest.xml" "$w/aar/"
  : > "$w/aar/R.txt"
  # (An app that shrinks its code keeps the native methods' classes as they are.)
  printf '%s\n' "-keep class ${pkg//\//.}.** { *; }" > "$w/aar/proguard.txt"
  # (The licences at its top, not in classes.jar: an app with both libraries would have two
  # files of one name to pack.)
  cp "$IMPL/LICENSE-MIT" "$IMPL/LICENSE-APACHE" "$IMPL/NOTICE" \
    "$IMPL/core/idn-voice-audio/NOTICE-libopus.txt" "$w/aar/"
  (cd "$w/aar" && zip -q -r -X "$aar" AndroidManifest.xml classes.jar R.txt proguard.txt \
    LICENSE-MIT LICENSE-APACHE NOTICE NOTICE-libopus.txt jni)

  # ---- The test app.
  local d="$dir/demo"
  "$KC" -nowarn -jvm-target 1.8 -no-reflect -classpath "$AJAR:$w/aar/classes.jar" -d "$w/demo-classes" \
    "$d"/src/"$pkg"/demo/*.kt
  mkdir -p "$w/dex"
  # (d8 notes, as "Info", every class of Kotlin 2's standard library whose metadata it
  # can't read: only shrinking needs it. Its errors are shown.)
  if ! "$BT/d8" --release --min-api "$MIN_API" --lib "$AJAR" --output "$w/dex" \
    $(find "$w/demo-classes" -name '*.class') "$w/aar/classes.jar" "$STDLIB" > "$w/d8.log" 2>&1; then
    grep -E "^Error|Exception" "$w/d8.log" | grep -v "^Info" | head -20 >&2
    exit 1
  fi
  "$BT/aapt2" link -o "$w/base.apk" --manifest "$d/AndroidManifest.xml" -I "$AJAR" \
    --min-sdk-version "$MIN_API" --target-sdk-version "$MIN_API" --version-name "$VER" --version-code 1
  cp "$w/dex/classes.dex" "$w/apk/"
  (cd "$w/apk" && zip -q -r -X "$w/base.apk" classes.dex lib)
  "$BT/zipalign" -p -f 4 "$w/base.apk" "$w/aligned.apk"
  "$BT/apksigner" sign --ks "$KS" --ks-pass pass:android --key-pass pass:android \
    --ks-key-alias idn-debug --out "$apk" "$w/aligned.apk"
  rm -rf "$w"
  echo "build-android: $aar"
  echo "build-android: $apk"
  ls -l "$aar" "$apk"
}

aar idn-android idn-android idn_android "$IMPL/media/idn-android/android" org/idn/android
aar idn-iem idn-iem-android idn_iem_android "$IMPL/media/idn-iem-android/android" org/idn/iem
