#!/bin/zsh
set -euo pipefail
cd "${0:A:h:h}"
profile="${1:-release}"
# CI runners install cargo outside ~/.cargo, so prefer the one on PATH.
cargo_bin="${CARGO:-$(command -v cargo || print -r -- "$HOME/.cargo/bin/cargo")}"
case "$profile" in
  release) "$cargo_bin" build --release ;;
  debug) "$cargo_bin" build ;;
  *) print -u2 'Usage: scripts/bundle.sh [release|debug]'; exit 1 ;;
esac
mkdir -p "$PWD/dist"
staging_dir="$(mktemp -d "$PWD/dist/.sonora-bundle.XXXXXX")"
trap 'rm -rf "$staging_dir"' EXIT
app_path="$staging_dir/Sonora.app"
mkdir -p "$app_path/Contents/MacOS" "$app_path/Contents/Frameworks" "$app_path/Contents/Resources"
cp "target/$profile/sonora" "$app_path/Contents/MacOS/sonora"
# Bundle libonnxruntime.dylib in Contents/Frameworks for runtime dynamic loading.
# If absent locally, fetch the pinned official macOS arm64 release into target/ort-cache.
ort_dylib="${ORT_DYLIB_PATH:-}"
if [[ -z "$ort_dylib" || ! -f "$ort_dylib" ]]; then
  for candidate in target/$profile/libonnxruntime.dylib(N) target/ort-cache/libonnxruntime.dylib(N); do
    ort_dylib="$candidate"
    break
  done
fi
if [[ -z "$ort_dylib" || ! -f "$ort_dylib" ]] && command -v curl >/dev/null; then
  ort_version="${SONORA_ORT_VERSION:-1.22.0}"
  ort_arch="$(uname -m)"
  if [[ "$ort_arch" == "arm64" ]]; then
    ort_slug="onnxruntime-osx-arm64-${ort_version}"
  else
    ort_slug="onnxruntime-osx-x86_64-${ort_version}"
  fi
  mkdir -p target/ort-cache
  ort_tgz="target/ort-cache/${ort_slug}.tgz"
  if curl -fsSL "https://github.com/microsoft/onnxruntime/releases/download/v${ort_version}/${ort_slug}.tgz" -o "$ort_tgz"; then
    tar -xzf "$ort_tgz" -C target/ort-cache
    extracted="target/ort-cache/${ort_slug}/lib/libonnxruntime.${ort_version}.dylib"
    if [[ -f "$extracted" ]]; then
      cp "$extracted" target/ort-cache/libonnxruntime.dylib
      ort_dylib="target/ort-cache/libonnxruntime.dylib"
    fi
  else
    print -u2 'Warning: could not download libonnxruntime.dylib; karaoke mode will be unavailable in this bundle.'
  fi
fi
if [[ -n "$ort_dylib" && -f "$ort_dylib" ]]; then
  cp "$ort_dylib" "$app_path/Contents/Frameworks/libonnxruntime.dylib"
fi
if [[ ! -f assets/Sonora.icns ]]; then
  mkdir -p target/Sonora.iconset
  /usr/bin/swift scripts/icon.swift target/Sonora.iconset
  /usr/bin/iconutil -c icns target/Sonora.iconset -o assets/Sonora.icns
fi
cp assets/Sonora.icns "$app_path/Contents/Resources/"
cat > "$app_path/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>Sonora</string>
<key>CFBundleDisplayName</key><string>Sonora</string>
<key>CFBundleIdentifier</key><string>app.sonora.player</string>
<key>CFBundleExecutable</key><string>sonora</string>
<key>CFBundleIconFile</key><string>Sonora.icns</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.1.0</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>Sonora connects to the Navidrome server you enter to browse and play your music.</string>
<key>NSPrincipalClass</key><string>NSApplication</string>
</dict></plist>
PLIST
# macOS ties privacy grants (Local Network, files on network volumes) to the
# signing identity. One stable identity for local builds and releases keeps
# them across rebuilds and updates; an ad-hoc signature changes every build.
# SONORA_CODESIGN_IDENTITY wins, then a "Sonora Code Signing" certificate in
# the keychain (the one the release secrets hold), then ad hoc.
identity="${SONORA_CODESIGN_IDENTITY:-}"
if [[ -z "$identity" ]] &&
  /usr/bin/security find-identity -p codesigning | grep -q '"Sonora Code Signing"'; then
  identity="Sonora Code Signing"
fi
if [[ -z "$identity" ]]; then
  print -u2 'No "Sonora Code Signing" certificate: signing ad hoc, so macOS asks for permissions again.'
fi
for dylib in "$app_path"/Contents/Frameworks/*.dylib(N); do
  /usr/bin/codesign --force --sign "${identity:--}" "$dylib"
done
/usr/bin/codesign --force --sign "${identity:--}" "$app_path"
/usr/bin/codesign --verify --deep --strict "$app_path"
destination="$PWD/dist/Sonora.app"
# Replace the bundle without overwriting the running executable's inode.
if [[ -d "$destination" ]]; then
  mv "$destination" "$staging_dir/previous.app"
fi
if ! mv "$app_path" "$destination"; then
  if [[ -d "$staging_dir/previous.app" ]]; then
    mv "$staging_dir/previous.app" "$destination"
  fi
  exit 1
fi
print "Built $destination"
