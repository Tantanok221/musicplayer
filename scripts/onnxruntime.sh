#!/usr/bin/env bash
# Prints the path of ONNX Runtime's shared library for this machine, which
# karaoke mode loads at run time. The library comes from Microsoft's official
# NuGet package (Microsoft.ML.OnnxRuntime), checked against a pinned SHA-256
# and cached in CACHE_DIR.
# Usage: scripts/onnxruntime.sh CACHE_DIR
set -euo pipefail

if (( $# != 1 )); then
  printf '%s\n' 'Usage: scripts/onnxruntime.sh CACHE_DIR' >&2
  exit 1
fi
cache=$1
version=1.22.0
sha256=d571e63a2329baacb713f441e65ad75284de354db6e1ac435fe4bebbb417986a

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) rid=osx-arm64 lib=libonnxruntime.dylib ;;
  Darwin-x86_64) rid=osx-x64 lib=libonnxruntime.dylib ;;
  Linux-x86_64) rid=linux-x64 lib=libonnxruntime.so ;;
  Linux-aarch64 | Linux-arm64) rid=linux-arm64 lib=libonnxruntime.so ;;
  *)
    printf 'ONNX Runtime has no build for %s %s.\n' "$(uname -s)" "$(uname -m)" >&2
    exit 1
    ;;
esac

out="$cache/$version/$rid/$lib"
if [[ -f $out ]]; then
  printf '%s\n' "$out"
  exit 0
fi

package="$cache/microsoft.ml.onnxruntime.$version.nupkg"
checksum() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1" | cut -d ' ' -f 1
  else
    shasum -a 256 "$1" | cut -d ' ' -f 1
  fi
}
mkdir -p "$cache" "$(dirname "$out")"
if [[ ! -f $package ]] || [[ $(checksum "$package") != "$sha256" ]]; then
  curl -fsSL --retry 3 -o "$package.part" \
    "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/$version/microsoft.ml.onnxruntime.$version.nupkg"
  actual=$(checksum "$package.part")
  if [[ $actual != "$sha256" ]]; then
    rm -f "$package.part"
    printf 'ONNX Runtime package checksum mismatch: expected %s, got %s.\n' "$sha256" "$actual" >&2
    exit 1
  fi
  mv -f "$package.part" "$package"
fi

# A NuGet package is a zip file.
member="runtimes/$rid/native/$lib"
if command -v unzip >/dev/null; then
  unzip -p "$package" "$member" > "$out.part"
else
  python3 -c 'import sys, zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read(sys.argv[2]))' \
    "$package" "$member" > "$out.part"
fi
if [[ ! -s $out.part ]]; then
  rm -f "$out.part"
  printf 'The ONNX Runtime package has no %s.\n' "$member" >&2
  exit 1
fi
chmod 755 "$out.part"
mv -f "$out.part" "$out"
printf '%s\n' "$out"
