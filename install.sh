#!/usr/bin/env bash
#
# AVCS installer: downloads the `avcs` executable of a GitHub Release, checks it
# against the SHA256SUMS of that release, and puts it on your PATH.
#
#   curl -fsSL https://raw.githubusercontent.com/izagood/avcs/main/install.sh | bash
#
# Run it again to upgrade. If anything fails, nothing is installed and an `avcs`
# that is already there stays as it is.
#
# Usage:
#   install.sh [--version <version>] [--bin-dir <dir>] [--name <cmd>]
#
# Options:
#   --version <version>  release to install, such as 0.52.0
#                        (default: $AVCS_VERSION, else the latest)
#   --bin-dir <dir>      where to put it (default: $AVCS_BIN_DIR, else ~/.local/bin)
#   --name <cmd>         name of the command (default: avcs)
#   -h, --help           show this help
#
set -euo pipefail

usage() {
  cat <<'EOF'
usage: install.sh [--version <version>] [--bin-dir <dir>] [--name <cmd>]

  --version <version>  release to install, such as 0.52.0
                       (default: $AVCS_VERSION, else the latest)
  --bin-dir <dir>      where to put it (default: $AVCS_BIN_DIR, else ~/.local/bin)
  --name <cmd>         name of the command (default: avcs)
EOF
}

err() { echo "avcs install: $*" >&2; exit 1; }

TMP=""
NEW=""
cleanup() {
  [ -z "$TMP" ] || rm -rf "$TMP"
  [ -z "$NEW" ] || rm -f "$NEW"
}

# The build for this machine, by the name it has in the release.
target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  # A shell under Rosetta calls an Apple silicon Mac x86_64.
  if [ "$os" = Darwin ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
    arch=arm64
  fi
  case "$os-$arch" in
    Darwin-arm64) echo aarch64-apple-darwin ;;
    Linux-x86_64) echo x86_64-unknown-linux-gnu ;;
    Linux-aarch64 | Linux-arm64) echo aarch64-unknown-linux-gnu ;;
    *) err "there is no build for $os $arch. Build it from source: https://github.com/izagood/avcs#install" ;;
  esac
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum <"$1"
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 <"$1"
  else
    err "neither sha256sum nor shasum was found, so the download cannot be checked. Nothing was installed."
  fi | cut -d ' ' -f 1
}

# In a function that is called on the last line, so a script that was cut off while
# downloading does nothing.
main() {
  local version="${AVCS_VERSION:-}" bin_dir="${AVCS_BIN_DIR:-}" name=avcs
  while [ $# -gt 0 ]; do
    case "$1" in
      --version | --bin-dir | --name)
        [ -n "${2:-}" ] || err "$1 needs a value"
        case "$1" in
          --version) version="$2" ;;
          --bin-dir) bin_dir="$2" ;;
          --name) name="$2" ;;
        esac
        shift 2
        ;;
      --ref | --dir) err "$1 is gone: this installs a released executable and keeps no checkout. Choose a release with --version." ;;
      -h | --help) usage; exit 0 ;;
      *) echo "avcs install: unknown option '$1'" >&2; exit 2 ;;
    esac
  done
  [ -z "${AVCS_REF:-}" ] || err "AVCS_REF is gone: choose a release with --version or AVCS_VERSION."
  case "$name" in */* | . | ..) err "'$name' is not a command name" ;; esac
  if [ -z "$bin_dir" ]; then
    [ -n "${HOME:-}" ] || err "HOME is not set, so pass --bin-dir."
    bin_dir="$HOME/.local/bin"
  fi

  command -v curl >/dev/null 2>&1 || err "curl is required"
  # AVCS_RELEASES_URL is for the tests. Only they may go without https.
  local url="${AVCS_RELEASES_URL:-https://github.com/izagood/avcs/releases}" proto='=https'
  case "$url" in http://127.0.0.1:*) proto='=http' ;; esac
  local get=(curl -fsSL --proto "$proto" --retry 2 --connect-timeout 20)

  # Settle on one version first, so that the archive and its checksum are of the same release.
  if [ -z "$version" ]; then
    version="$("${get[@]}" -o /dev/null -w '%{url_effective}' "$url/latest")" || err "could not find the latest release at $url. Nothing was installed."
    case "$version" in
      */tag/v*) version="${version##*/tag/}" ;;
      *) err "there is no release at $url yet. Nothing was installed." ;;
    esac
  fi
  version="${version#v}"
  [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || err "'$version' is not a version such as 0.52.0"

  local target archive
  target="$(target)"
  archive="avcs-$target.tar.gz"
  trap cleanup EXIT
  TMP="$(mktemp -d)"

  echo "downloading: avcs $version ($target)"
  local file
  for file in SHA256SUMS "$archive"; do
    "${get[@]}" -o "$TMP/$file" "$url/download/v$version/$file" ||
      err "could not download $file of version $version. Check the network, and that the release exists and has it: $url. Nothing was installed."
  done

  local want got
  want="$(awk -v file="$archive" '$2 == file { print $1 }' "$TMP/SHA256SUMS")"
  [[ "$want" =~ ^[0-9a-f]{64}$ ]] || err "SHA256SUMS of version $version has no checksum for $archive. Nothing was installed."
  got="$(sha256 "$TMP/$archive")"
  [ "$got" = "$want" ] || err "the checksum of $archive is wrong (expected $want, got $got). Nothing was installed."

  tar -xzf "$TMP/$archive" -C "$TMP" avcs || err "could not unpack $archive. Nothing was installed."
  # Run it before it replaces one that works: an old glibc or musl shows here.
  got="$("$TMP/avcs" version)" || err "avcs $version does not run on this system (Linux needs glibc 2.28 or newer). Nothing was installed."
  [ "$got" = "avcs $version" ] || err "the executable says '$got' and not 'avcs $version'. Nothing was installed."

  mkdir -p "$bin_dir"
  local installed="$bin_dir/$name"
  [ ! -d "$installed" ] || err "$installed is a directory"
  # Renamed into place, so there is always either the old one or the new one.
  NEW="$(mktemp "$bin_dir/.avcs-install.XXXXXX")"
  cp "$TMP/avcs" "$NEW"
  chmod 755 "$NEW"
  mv -f "$NEW" "$installed"
  NEW=""
  echo "installed:   $installed"

  local old="${AVCS_HOME:-${HOME:-}/.local/share/avcs}"
  if [ -f "$old/src/cli.ts" ]; then
    echo "note:        $old is from an earlier installer and is no longer used. You can delete it."
  fi
  case ":$PATH:" in
    *":$bin_dir:"*) echo "ready:       run \`$name help\` to get started." ;;
    *)
      echo
      echo "NOTE: $bin_dir is not on your PATH. Add it, e.g.:"
      echo "  echo 'export PATH=\"$bin_dir:\$PATH\"' >> ~/.bashrc && source ~/.bashrc"
      ;;
  esac
}

main "$@"
