#!/usr/bin/env bash
# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

# Installs dd-test-wrapper from a GitHub release:
#
#   curl -fsSL https://github.com/DataDog/dd-test-rs/releases/latest/download/install.sh | bash
#   curl -fsSL .../install.sh | bash -s -- --version v1.2.3 --dir /usr/local/bin
#
# It downloads the release archive for this host and checks it against the
# release's SHA256SUMS. Settings, as options or environment variables:
#
#   --version, DD_TEST_RS_INSTALL_VERSION   release tag, or latest (the default)
#   --dir, DD_TEST_RS_INSTALL_DIR           destination directory ($HOME/.local/bin)
#   DD_TEST_RS_INSTALL_DOWNLOAD_URL         base URL of a mirror of the release files
#   GITHUB_TOKEN                            token to download from github.com
set -euo pipefail

repo=DataDog/dd-test-rs
version=${DD_TEST_RS_INSTALL_VERSION:-latest}
dir=${DD_TEST_RS_INSTALL_DIR:-}

say() { echo "dd-test-rs install: $*" >&2; }

usage() {
  cat <<'EOF'
Installs dd-test-wrapper from a GitHub release of DataDog/dd-test-rs.

Usage: install.sh [--version <tag>] [--dir <directory>]

  --version <tag>    Release tag to install, such as v0.2.2. Defaults to latest.
  --dir <directory>  Directory to install into. Defaults to $HOME/.local/bin.
  -h, --help         Print this help.

Environment variables:
  DD_TEST_RS_INSTALL_VERSION       Same as --version.
  DD_TEST_RS_INSTALL_DIR           Same as --dir.
  DD_TEST_RS_INSTALL_DOWNLOAD_URL  Base URL of a mirror of the release files.
  GITHUB_TOKEN                     Token to download from github.com.
EOF
}

set_option() { # option value
  case $1 in
    version) version=$2 ;;
    dir) dir=$2 ;;
  esac
}

while [ $# -gt 0 ]; do
  case $1 in
    -h | --help)
      usage
      exit 0
      ;;
    --version | --dir)
      option=${1#--}
      if [ $# -lt 2 ] || [ -z "$2" ]; then
        say "$1 needs a value"
        exit 2
      fi
      set_option "$option" "$2"
      shift 2
      ;;
    --version=* | --dir=*)
      option=${1%%=*}
      value=${1#*=}
      if [ -z "$value" ]; then
        say "$option needs a value"
        exit 2
      fi
      set_option "${option#--}" "$value"
      shift
      ;;
    *)
      say "unknown option $1"
      exit 2
      ;;
  esac
done

if [ -z "$dir" ]; then
  if [ -z "${HOME:-}" ]; then
    say "HOME is not set: pass --dir"
    exit 1
  fi
  dir=$HOME/.local/bin
fi

re='^v?[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'
if [ "$version" != latest ] && ! [[ "$version" =~ $re ]]; then
  say "invalid version $version: expected latest or vMAJOR.MINOR.PATCH"
  exit 2
fi

# The release tag has a leading v; dd-test-wrapper --version prints the version alone.
bare=${version#v}
tag=v$bare
if [ "$version" = latest ]; then
  base=https://github.com/$repo/releases/latest/download
else
  base=https://github.com/$repo/releases/download/$tag
fi
base=${DD_TEST_RS_INSTALL_DOWNLOAD_URL:-$base}
base=${base%/}
# Messages show the URL without the user information or query that a mirror's URL can carry.
shown=$(printf '%s\n' "$base" | sed -e 's|^\([A-Za-z][A-Za-z0-9+.-]*://\)[^/@]*@|\1|' -e 's|[?#].*||')

system=$(uname -s)
machine=$(uname -m)
case $system in
  Linux) os=linux ;;
  Darwin) os=darwin ;;
  *)
    say "unsupported operating system $system: dd-test-wrapper supports Linux and macOS"
    exit 1
    ;;
esac
case $machine in
  x86_64 | amd64) arch=amd64 ;;
  aarch64 | arm64) arch=arm64 ;;
  *)
    say "unsupported architecture $machine: dd-test-wrapper supports x86_64 and arm64"
    exit 1
    ;;
esac
asset=dd-test-wrapper-$os-$arch.tar.gz

fetch() { # url file
  if command -v curl > /dev/null; then
    # A first -q keeps .curlrc out, which can add location-trusted and forward the token.
    if [ -z "${GITHUB_TOKEN:-}" ] || [ "${1#https://github.com/}" = "$1" ]; then
      curl -q -fsSL --retry 3 -o "$2" "$1"
    else
      case $GITHUB_TOKEN in
        *[[:cntrl:]]* | *'"'* | *[\\]*)
          say "GITHUB_TOKEN cannot contain control characters, quotes or backslashes"
          return 1
          ;;
      esac
      # From a config on stdin: the token stays out of the process arguments.
      printf 'header = "Authorization: Bearer %s"\n' "$GITHUB_TOKEN" |
        curl -q -fsSL --retry 3 -K - -o "$2" "$1"
    fi
  elif command -v wget > /dev/null; then
    # Without --header: wget sends headers again to another host after a redirect.
    wget -q -O "$2" "$1"
  else
    say "curl or wget is required"
    return 1
  fi
}

sha256() { # file
  if command -v sha256sum > /dev/null; then
    sha256sum < "$1" | cut -d ' ' -f 1
  elif command -v shasum > /dev/null; then
    shasum -a 256 < "$1" | cut -d ' ' -f 1
  else
    openssl dgst -sha256 < "$1" | sed 's/.* //'
  fi
}

mkdir -p -- "$dir"
dir=$(CDPATH='' cd -- "$dir" && pwd)
target=$dir/dd-test-wrapper
if [ -d "$target" ]; then
  say "$target is a directory"
  exit 1
fi

temp=$(mktemp -d)
# Also the partial copy beside the target, after a signal during publish.
partial=
trap 'rm -rf "$temp" ${partial:+"$partial"}' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

publish() { # file
  # Beside the target, in a file that mktemp creates, then renamed over it: a
  # copy that fails, as on a full disk, keeps the installed dd-test-wrapper.
  if ! partial=$(mktemp "$target.tmp.XXXXXX"); then
    say "cannot write in $dir"
    exit 1
  fi
  if ! { cp "$1" "$partial" && chmod 0755 "$partial"; }; then
    say "cannot write $target"
    exit 1
  fi
  if ! installed=$("$partial" --version 2> /dev/null); then
    say "downloaded dd-test-wrapper does not run"
    exit 1
  fi
  if [ "$version" != latest ] && [ "$installed" != "dd-test-wrapper $bare" ]; then
    say "downloaded binary reports '$installed', expected 'dd-test-wrapper $bare'"
    exit 1
  fi
  if ! mv -f "$partial" "$target"; then
    say "cannot write $target"
    exit 1
  fi
  partial=
}

current=
if [ -x "$target" ]; then
  current=$("$target" --version 2> /dev/null || true)
fi

status=
if [ "$version" != latest ] && [ "$current" = "dd-test-wrapper $bare" ]; then
  status="already installed"
  installed=$current
else
  if ! command -v tar > /dev/null; then
    say "tar is required"
    exit 1
  fi
  if ! command -v sha256sum > /dev/null && ! command -v shasum > /dev/null && ! command -v openssl > /dev/null; then
    say "sha256sum, shasum or openssl is required"
    exit 1
  fi
  if ! fetch "$base/SHA256SUMS" "$temp/SHA256SUMS"; then
    say "no SHA256SUMS at $shown"
    exit 1
  fi
  want=$(awk -v asset="$asset" '$2 == asset || $2 == "*" asset { print $1 }' "$temp/SHA256SUMS")
  if [ -z "$want" ]; then
    say "no $asset in SHA256SUMS at $shown"
    exit 1
  fi
  if ! fetch "$base/$asset" "$temp/$asset"; then
    say "no $asset at $shown"
    exit 1
  fi
  got=$(sha256 "$temp/$asset")
  if [ "$want" != "$got" ]; then
    say "$asset does not match SHA256SUMS: expected $want, got $got"
    exit 1
  fi
  if ! tar -xzf "$temp/$asset" -C "$temp" dd-test-wrapper || [ ! -f "$temp/dd-test-wrapper" ]; then
    say "$asset does not contain dd-test-wrapper"
    exit 1
  fi
  publish "$temp/dd-test-wrapper"
  status=installed
fi

say "$installed in $target ($status)"

# A step's own PATH does not reach the next steps: GitHub Actions adds what
# GITHUB_PATH lists, even when this step's PATH already has the directory.
if [ -n "${GITHUB_PATH:-}" ]; then
  case $dir in
    *$'\n'* | *$'\r'*)
      say "install directory cannot contain newlines"
      exit 1
      ;;
  esac
  echo "$dir" >> "$GITHUB_PATH"
  say "added $dir to PATH for the next steps"
else
  case ":$PATH:" in
    *":$dir:"*) ;;
    *) say "add $dir to PATH" ;;
  esac
  # A shell runs the first dd-test-wrapper on PATH, which can be another one.
  first=$(command -v dd-test-wrapper || true)
  if [ -n "$first" ] && ! [ "$first" -ef "$target" ]; then
    say "another dd-test-wrapper comes first on PATH, $first: remove it, or put $dir before its directory"
  fi
fi
