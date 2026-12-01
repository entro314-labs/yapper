#!/bin/sh
# Signs the bundled libappleai.dylib with the build's Developer ID. Runs as Tauri's
# beforeBundleCommand (tauri.macos.conf.json): after build.rs has copied the dylib into
# src-tauri/resources/ and before the bundler copies it into the .app.
#
# Tauri signs the app's executables and sidecars, but files listed under bundle.resources are
# only sealed, never code-signed, so the prebuilt dylib keeps its ad-hoc linker signature. Apple's
# notary rejects a bundle containing any Mach-O without a Developer ID signature and a secure
# timestamp, so this has to happen before notarization can pass.
#
# With APPLE_SIGNING_IDENTITY unset (or "-") the bundle itself is ad-hoc signed, and the dylib is
# left as it is.
set -eu

identity="${APPLE_SIGNING_IDENTITY:-}"
dylib="$(dirname "$0")/../resources/libappleai.dylib"

if [ -z "$identity" ] || [ "$identity" = "-" ]; then
  echo "sign-bundled-dylib: APPLE_SIGNING_IDENTITY unset; libappleai.dylib stays ad-hoc like the bundle"
  exit 0
fi
if [ ! -f "$dylib" ]; then
  echo "sign-bundled-dylib: $dylib is missing; build.rs should have staged it" >&2
  exit 1
fi

codesign --force --timestamp --options runtime --sign "$identity" "$dylib"
echo "sign-bundled-dylib: signed libappleai.dylib with $identity"
