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
# Two Android API levels:
# - What both are built against, COMPILE_API below: the SDK's platform (android.jar) and
#   build-tools, and the level the test apps target.
# - The oldest Android each runs on, its own: the `minSdkVersion` of its manifest, which
#   must be the one its `aar` line at the end of this script names. The NDK's compilers and
#   linker for its native code, d8 and its test app's minimum follow it (the test apps'
#   manifests have no `uses-sdk`).
# Kotlin code calling something newer than its library's minimum isn't found by the
# compiler, which sees the whole of COMPILE_API; native code is (check_symbols).
#
# Tools (build-kit/android, see env.sh): the NDK, a JDK, the Kotlin compiler and the SDK's
# platform and build-tools of COMPILE_API. Run under the heavy-build lock
# (scripts/lock.sh): package.sh holds it (IDN_HEAVY_LOCK_HELD=1), else it takes it itself.
set -euo pipefail
IMPL="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="$(cd "$IMPL/.." && pwd)"
K="$ROOT/build-kit/android"
# shellcheck source=/dev/null
source "$K/env.sh"
export JAVA_HOME="$K/jdk"
export PATH="$JAVA_HOME/bin:$PATH"
COMPILE_API=34
SDK="$K/sdk"
BT="$SDK/build-tools/$COMPILE_API.0.0"
AJAR="$SDK/platforms/android-$COMPILE_API/android.jar"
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

# The NDK's compilers and linker for API level $1, in place of the level env.sh names
# (`…/<target>-linux-android<API>-clang`, in CC_, CXX_ and CARGO_TARGET_…_LINKER).
use_ndk_api() {
  local api="$1" t v
  for t in aarch64_linux_android armv7_linux_androideabi x86_64_linux_android; do
    for v in "CC_$t" "CXX_$t" "CARGO_TARGET_${t^^}_LINKER"; do
      if ! [[ "${!v:-}" =~ ^(.*-linux-android(eabi)?)[0-9]+(-clang(\+\+)?)$ ]]; then
        echo "build-android: $v is no NDK compiler of an API level: ${!v:-not set} (env.sh)" >&2
        exit 1
      fi
      export "$v=${BASH_REMATCH[1]}$api${BASH_REMATCH[3]}"
      [ -x "${!v}" ] || { echo "build-android: missing ${!v}" >&2; exit 1; }
    done
  done
}

# Every symbol the native library $1 needs is in the system libraries of API level $3, for
# the target $2 (as the NDK's folders name it). The link itself doesn't tell: a shared
# library may leave symbols open, and then it isn't loaded on the phone ("cannot locate
# symbol"). Weak ones may be missing: their callers ask first.
check_symbols() {
  local so="$1" libs="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/sysroot/usr/lib/$2/$3"
  local dyn needed l names wanted missing had=""
  dyn="$("$TC/llvm-readelf" -dW "$so")"
  needed="$(sed -n 's/.*(NEEDED).*\[\(.*\)\].*/\1/p' <<<"$dyn")"
  for l in $needed; do
    [ -f "$libs/$l" ] || { echo "build-android: $so needs $l, which Android API $3 doesn't have" >&2; return 1; }
    names="$("$TC/llvm-nm" -D --defined-only "$libs/$l")"
    had+="$names"$'\n'
  done
  wanted="$("$TC/llvm-nm" -D --undefined-only "$so")"
  # (Names without their version: `malloc@LIBC`.)
  wanted="$(awk '$1 == "U" { sub(/@.*/, "", $2); print $2 }' <<<"$wanted" | LC_ALL=C sort -u)"
  had="$(awk 'NF { sub(/@.*/, "", $NF); print $NF }' <<<"$had" | LC_ALL=C sort -u)"
  if [ -z "$wanted" ] || [ -z "$had" ]; then
    echo "build-android: $so: no symbols read, nothing checked" >&2
    return 1
  fi
  missing="$(LC_ALL=C comm -23 <(printf '%s\n' "$wanted") <(printf '%s\n' "$had"))"
  if [ -n "$missing" ]; then
    echo "build-android: error: $so needs what Android API $3 doesn't have:" $missing >&2
    return 1
  fi
}

# One library: `aar NAME API CRATE LIB DIR PKG`: the crate's native library LIB (libLIB.so)
# for each ABI, the Kotlin API in DIR/src/PKG, the AAR NAME-VER.aar, and the test app from
# DIR/demo (its code in DIR/demo/src/PKG/demo). API: the oldest Android it runs on, as its
# manifest says.
aar() {
  local name="$1" min_api="$2" crate="$3" lib="$4" dir="$5" pkg="$6"
  local aar="$OUT/$name-$VER.aar" apk="$OUT/$name-demo-$VER.apk" w="$OUT/work-$name"
  local api
  api="$(sed -n 's/.*android:minSdkVersion="\([0-9]*\)".*/\1/p' "$dir/AndroidManifest.xml" | head -1)"
  [ "$api" = "$min_api" ] || { echo "build-android: $name's minSdkVersion is ${api:-none}, not $min_api" >&2; exit 1; }
  use_ndk_api "$min_api"
  # A library of an older level has a target folder of its own: in one folder the two
  # libraries' shared crates would be built anew for each, every time (another linker).
  local target="$IMPL/target"
  [ "$min_api" = "$COMPILE_API" ] || target="$IMPL/target/android-api$min_api"
  # This version's earlier AAR and test app go first: a build that fails leaves none to be
  # taken for this one's.
  rm -f "$aar" "$apk"
  rm -rf "$w" && mkdir -p "$w"

  # ---- The native library, one per ABI (stripped: symbols stay in target/).
  for pair in aarch64-linux-android:arm64-v8a armv7-linux-androideabi:armeabi-v7a x86_64-linux-android:x86_64; do
    local triple="${pair%%:*}" abi="${pair##*:}"
    echo "build-android: $name $abi"
    local log
    log="$(IDN_BUILD="${IDN_BUILD:-dev}" remapped "$triple" "$CAP" "android-$name-$abi" 16G 8 build --release --target-dir "$target" --target "$triple" -p "$crate" 2>&1)" || true
    # (A failed build may leave an older library in target/: its exit decides.)
    if ! grep -q "cargo exit 0" <<<"$log"; then
      grep -E "^error|cargo exit" <<<"$log" | sed -n '1,8p' >&2
      printf '%s\n' "$log" > "$OUT/$name-$abi.log"
      echo "build-android: $name $abi: the build failed; its full output: $OUT/$name-$abi.log" >&2
      exit 1
    fi
    local so="$target/$triple/release/lib$lib.so"
    [ -f "$so" ] || { echo "build-android: no $so" >&2; exit 1; }
    mkdir -p "$w/aar/jni/$abi" "$w/apk/lib/$abi"
    "$TC/llvm-strip" --strip-unneeded -o "$w/aar/jni/$abi/lib$lib.so" "$so"
    # (The NDK's folders name 32-bit ARM without its version.)
    check_symbols "$w/aar/jni/$abi/lib$lib.so" "${triple/#armv7-/arm-}" "$min_api" || exit 1
    echo "build-android: $name $abi: every system symbol it needs is in API $min_api"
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
  if ! "$BT/d8" --release --min-api "$min_api" --lib "$AJAR" --output "$w/dex" \
    $(find "$w/demo-classes" -name '*.class') "$w/aar/classes.jar" "$STDLIB" > "$w/d8.log" 2>&1; then
    grep -E "^Error|Exception" "$w/d8.log" | grep -v "^Info" | head -20 >&2
    exit 1
  fi
  "$BT/aapt2" link -o "$w/base.apk" --manifest "$d/AndroidManifest.xml" -I "$AJAR" \
    --min-sdk-version "$min_api" --target-sdk-version "$COMPILE_API" --version-name "$VER" --version-code 1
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

aar idn-android 34 idn-android idn_android "$IMPL/media/idn-android/android" org/idn/android
aar idn-iem 29 idn-iem-android idn_iem_android "$IMPL/media/idn-iem-android/android" org/idn/iem
