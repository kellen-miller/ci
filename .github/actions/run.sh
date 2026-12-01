#!/usr/bin/env bash
# Bootstrap only: verify a fixed release before handing all operation logic to Rust.
set -euo pipefail
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)"
if [[ "${RUNNER_OS:-}" == Windows || "${OSTYPE:-}" == msys* ]]; then
  root="$(cd -- "$root" && pwd -W)"
  CI_BINARY="${CI_BINARY:-}"
  CI_BINARY="${CI_BINARY//\\//}"
fi
export CI_ROOT="$root"
if [[ -n "${CI_BINARY:-}" ]]; then
  exec "$CI_BINARY" "$@"
fi
export CI_VERIFY_SOURCE=true

version="$(tr -d '\r\n' < "$root/runtime-version")"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo 'Invalid runtime version' >&2; exit 1; }
case "${RUNNER_OS:-$(uname -s)}/${RUNNER_ARCH:-$(uname -m)}" in
  Linux/X64|Linux/x86_64) target=x86_64-unknown-linux-musl ;;
  Linux/ARM64|Linux/aarch64) target=aarch64-unknown-linux-musl ;;
  macOS/X64|Darwin/x86_64) target=x86_64-apple-darwin ;;
  macOS/ARM64|Darwin/arm64) target=aarch64-apple-darwin ;;
  Windows/X64|MINGW*/x86_64) target=x86_64-pc-windows-msvc ;;
  *) echo 'Unsupported CI runtime platform' >&2; exit 1 ;;
esac
directory="${RUNNER_TEMP:?Set RUNNER_TEMP to a private directory}/personal-ci/$version/$target"
[[ "$target" != *windows* ]] || directory="${directory//\\//}"
mkdir -p "$directory"
archive="ci-$target.tar.gz"
base="https://github.com/kellen-miller/ci/releases/download/v$version"
# GitHub's release CDN intermittently returns transient errors (e.g. 618) and 404s
# right after a release is published, so retry every failure with exponential backoff.
download() {
  if ! curl --fail --silent --show-error --location --retry 5 --retry-all-errors --retry-max-time 240 --proto '=https' --proto-redir '=https' --connect-timeout 15 --max-time 120 "$1" -o "$2"; then
    rm -f "$2"
    echo "Failed to download CI runtime asset after retries: $1" >&2
    exit 1
  fi
}
if [[ ! -f "$directory/$archive" || ! -f "$directory/$archive.sha256" ]]; then
  download "$base/$archive" "$directory/$archive"
  download "$base/$archive.sha256" "$directory/$archive.sha256"
fi
expected="$(awk -v name="$archive" '$2 == name {print $1}' "$directory/$archive.sha256")"
[[ "$expected" =~ ^[0-9a-f]{64}$ ]] || { echo 'Invalid CI runtime checksum record' >&2; exit 1; }
if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "$directory/$archive" | awk '{print $1}')"
else
  actual="$(shasum -a 256 "$directory/$archive" | awk '{print $1}')"
fi
[[ "$actual" == "$expected" ]] || { rm -f "$directory/$archive" "$directory/$archive.sha256"; echo 'CI runtime checksum mismatch' >&2; exit 1; }
executable=ci
[[ "$target" != *windows* ]] || executable=ci.exe
(cd -- "$directory" && tar -xzf "$archive" "$executable")
chmod +x "$directory/$executable"
exec "$directory/$executable" "$@"
