#!/usr/bin/env bash
# Fails when shrinking a release APK stripped constructors that are only called through
# reflection: such an APK builds and starts, then crashes when the QR scanner opens.
#
# Usage: scripts/check-android-release.sh <apk>...   (needs ANDROID_HOME)
set -euo pipefail

dexdump=$(find "${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}/build-tools" -name dexdump | sort -V | tail -n 1)
registrars=(
  com/google/mlkit/common/internal/CommonComponentRegistrar
  com/google/mlkit/vision/common/internal/VisionCommonRegistrar
  com/google/mlkit/vision/barcode/internal/BarcodeRegistrar
)

[ "$#" -gt 0 ] || { echo "usage: $0 <apk>..." >&2; exit 2; }
status=0
for apk in "$@"; do
  # Class names that still have a constructor without parameters.
  constructors=$("$dexdump" "$apk" | awk -F"'" '
    /^  Class descriptor/ { class = $2 }
    /^      name  / { name = $2 }
    /^      type  / && name == "<init>" && $2 == "()V" { print class }
  ')
  for registrar in "${registrars[@]}"; do
    if ! grep -qxF "L$registrar;" <<<"$constructors"; then
      echo "$apk: ${registrar//\//.} lost its constructor" >&2
      status=1
    fi
  done
done
exit "$status"
