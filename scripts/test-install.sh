#!/usr/bin/env bash
# Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
# SPDX-License-Identifier: Apache-2.0

# Usage: test-install.sh
# Tests scripts/install.sh offline, from a local file:// mirror of a release.
# TEST_WRAPPER_BIN installs that dd-test-wrapper binary; without it, the tests
# install a stub that prints dd-test-wrapper 0.2.2.
set -euo pipefail

unset DD_TEST_RS_INSTALL_VERSION DD_TEST_RS_INSTALL_DIR DD_TEST_RS_INSTALL_DOWNLOAD_URL GITHUB_TOKEN

script=$(cd "$(dirname "$0")" && pwd)/install.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fail() {
  echo "not ok - $*" >&2
  exit 1
}

ok() { echo "ok - $*"; }

expect_status() { # status description command...
  local want=$1 description=$2 status=0
  shift 2
  "$@" > "$work/out" 2> "$work/err" || status=$?
  if [ "$status" != "$want" ]; then
    fail "$description: exit $status, want $want: $(cat "$work/err")"
  fi
}

contained() { # file text description
  if ! grep -Fq -- "$2" "$1"; then
    fail "$3: '$2' is not in $(cat "$1")"
  fi
}

sha256() { # file
  if command -v sha256sum > /dev/null; then
    sha256sum "$1"
  else
    shasum -a 256 "$1"
  fi
}

mode() { # file
  if stat -c %a "$1" 2> /dev/null; then
    return 0
  fi
  stat -f %Lp "$1"
}

release() { # directory
  mkdir -p "$1"
  cp "$binary" "$1/dd-test-wrapper"
  printf 'release notes\n' > "$1/README.md"
  tar -czf "$1/$asset" -C "$1" dd-test-wrapper README.md
  rm -f "$1/dd-test-wrapper" "$1/README.md"
  (cd "$1" && sha256 "$asset" > SHA256SUMS)
}

case $(uname -s) in
  Linux) os=linux ;;
  Darwin) os=darwin ;;
  *) fail "this host has no release archive: $(uname -s)" ;;
esac
case $(uname -m) in
  x86_64 | amd64) arch=amd64 ;;
  aarch64 | arm64) arch=arm64 ;;
  *) fail "this host has no release archive: $(uname -m)" ;;
esac
asset=dd-test-wrapper-$os-$arch.tar.gz

binary=$work/dd-test-wrapper
if [ -n "${TEST_WRAPPER_BIN:-}" ]; then
  cp "$TEST_WRAPPER_BIN" "$binary"
else
  cat > "$binary" <<'EOF'
#!/usr/bin/env bash
echo 'dd-test-wrapper 0.2.2'
EOF
fi
chmod 0755 "$binary"
version=$("$binary" --version | awk '{ print $NF }')

expect_status 0 "--help" "$script" --help
contained "$work/out" 'Usage: install.sh' "--help prints the usage"
expect_status 0 "-h" "$script" -h
contained "$work/out" 'Usage: install.sh' "-h prints the usage"
ok "--help and -h print the usage and exit 0"

expect_status 2 "an unknown option" "$script" --bogus
contained "$work/err" 'unknown option --bogus' "an unknown option is reported"
expect_status 2 "--version without a value" "$script" --version
contained "$work/err" '--version needs a value' "--version without a value is reported"
expect_status 2 "--dir without a value" "$script" --dir
contained "$work/err" '--dir needs a value' "--dir without a value is reported"
expect_status 2 "--version= without a value" "$script" --version=
contained "$work/err" '--version needs a value' "--version= without a value is reported"
expect_status 2 "--dir= without a value" "$script" --dir=
contained "$work/err" '--dir needs a value' "--dir= without a value is reported"
ok "unknown options and empty values exit 2"

for bad in v ../evil; do
  expect_status 2 "--version $bad" "$script" --version "$bad" --dir "$work/invalid-version"
  contained "$work/err" "invalid version $bad: expected latest or vMAJOR.MINOR.PATCH" "--version $bad is reported"
done
ok "an invalid version exits 2"

mkdir -p "$work/uname"
cat > "$work/uname/uname" <<'EOF'
#!/usr/bin/env bash
case $1 in
  -s) echo "${FAKE_UNAME_S:?}" ;;
  -m) echo "${FAKE_UNAME_M:?}" ;;
  *) exit 1 ;;
esac
EOF
chmod 0755 "$work/uname/uname"
expect_status 1 "an unsupported operating system" \
  env FAKE_UNAME_S=FreeBSD FAKE_UNAME_M=x86_64 PATH="$work/uname:$PATH" \
  "$script" --dir "$work/unsupported-os"
contained "$work/err" 'unsupported operating system FreeBSD' "an unsupported operating system is reported"
expect_status 1 "an unsupported architecture" \
  env FAKE_UNAME_S=Linux FAKE_UNAME_M=riscv64 PATH="$work/uname:$PATH" \
  "$script" --dir "$work/unsupported-arch"
contained "$work/err" 'unsupported architecture riscv64' "an unsupported architecture is reported"
ok "unsupported operating systems and architectures exit non-zero"

release "$work/release"
expect_status 0 "an install from a file:// mirror" \
  env -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/release" "$script" --dir "$work/install"
[ -x "$work/install/dd-test-wrapper" ] || fail "$work/install/dd-test-wrapper is not executable"
[ "$(mode "$work/install/dd-test-wrapper")" = 755 ] || fail "the installed dd-test-wrapper has mode $(mode "$work/install/dd-test-wrapper")"
[ "$("$work/install/dd-test-wrapper" --version)" = "$("$binary" --version)" ] ||
  fail "the installed dd-test-wrapper prints the wrong version"
cmp "$binary" "$work/install/dd-test-wrapper" || fail "the installed dd-test-wrapper is not the release binary"
ok "installs dd-test-wrapper from a file:// mirror"

expect_status 0 "--help without HOME" env -u HOME "$script" --help
contained "$work/out" 'Usage: install.sh' "--help prints the usage without HOME"
expect_status 0 "--dir without HOME" \
  env -u HOME -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/release" "$script" --dir "$work/no-home"
cmp "$binary" "$work/no-home/dd-test-wrapper" || fail "--dir without HOME installed another binary"
expect_status 1 "no HOME and no --dir" env -u HOME "$script"
contained "$work/err" 'HOME is not set: pass --dir' "an unset HOME without --dir is reported"
ok "an unset HOME works with --help and --dir, and exits non-zero without either"

for flag in "v$version" "$version"; do
  expect_status 0 "--version $flag" \
    env -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/release" "$script" --version "$flag" --dir "$work/pinned-$flag"
  cmp "$binary" "$work/pinned-$flag/dd-test-wrapper" || fail "--version $flag installed another binary"
  expect_status 0 "--version=$flag" \
    env -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/release" "$script" "--version=$flag" --dir "$work/pinned-eq-$flag"
  cmp "$binary" "$work/pinned-eq-$flag/dd-test-wrapper" || fail "--version=$flag installed another binary"
done
expect_status 0 "the environment variables" \
  env -u GITHUB_PATH DD_TEST_RS_INSTALL_VERSION="v$version" DD_TEST_RS_INSTALL_DIR="$work/env" \
  DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/release" "$script"
cmp "$binary" "$work/env/dd-test-wrapper" || fail "DD_TEST_RS_INSTALL_DIR installed another binary"
release "$work/idempotent"
expect_status 0 "the first install of a version" \
  env -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/idempotent" "$script" --version "v$version" --dir "$work/idempotent-bin"
rm -f "$work/idempotent/$asset" "$work/idempotent/SHA256SUMS"
expect_status 0 "a second install of the same version" \
  env -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/idempotent" "$script" --version "v$version" --dir "$work/idempotent-bin"
contained "$work/err" 'already installed' "a second install of the same version downloads nothing"
cmp "$binary" "$work/idempotent-bin/dd-test-wrapper" || fail "a second install replaced dd-test-wrapper"
ok "reads the version and the directory from the options and the environment, and keeps an installed version"

release "$work/mismatch"
printf 'x' >> "$work/mismatch/$asset"
mkdir -p "$work/mismatch-bin"
cp "$binary" "$work/mismatch-bin/dd-test-wrapper"
chmod 0755 "$work/mismatch-bin/dd-test-wrapper"
expect_status 1 "an archive that does not match SHA256SUMS" \
  env -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/mismatch" "$script" --dir "$work/mismatch-bin"
contained "$work/err" 'does not match SHA256SUMS' "an archive that does not match SHA256SUMS is reported"
cmp "$binary" "$work/mismatch-bin/dd-test-wrapper" || fail "an archive that does not match SHA256SUMS replaced dd-test-wrapper"
ok "an archive that does not match SHA256SUMS exits non-zero and keeps the installed dd-test-wrapper"

release "$work/other-version"
mkdir -p "$work/other-version-bin"
cp "$binary" "$work/other-version-bin/dd-test-wrapper"
chmod 0755 "$work/other-version-bin/dd-test-wrapper"
expect_status 1 "an archive of another version" \
  env -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/other-version" "$script" --version v9.9.9 --dir "$work/other-version-bin"
contained "$work/err" "downloaded binary reports 'dd-test-wrapper $version', expected 'dd-test-wrapper 9.9.9'" \
  "an archive of another version is reported"
cmp "$binary" "$work/other-version-bin/dd-test-wrapper" || fail "an archive of another version replaced dd-test-wrapper"
[ -z "$(find "$work/other-version-bin" -name '*.tmp.*')" ] || fail "an archive of another version left a partial file"
ok "an archive of another version exits non-zero, keeps the installed dd-test-wrapper and leaves no partial file"

release "$work/no-entry"
printf '0000000000000000000000000000000000000000000000000000000000000000  dd-test-wrapper-windows-amd64.tar.gz\n' > "$work/no-entry/SHA256SUMS"
expect_status 1 "a SHA256SUMS without the archive" \
  env -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/no-entry" "$script" --dir "$work/no-entry-bin"
contained "$work/err" "no $asset in SHA256SUMS" "a SHA256SUMS without the archive is reported"
ok "a SHA256SUMS without the archive exits non-zero"

release "$work/path"
: > "$work/github-path"
expect_status 0 "GITHUB_PATH set" \
  env GITHUB_PATH="$work/github-path" DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/path" "$script" --dir "$work/path-bin"
[ "$(cat "$work/github-path")" = "$(cd "$work/path-bin" && pwd)" ] || fail "GITHUB_PATH does not list $(cd "$work/path-bin" && pwd)"
expect_status 0 "GITHUB_PATH unset, outside PATH" \
  env -u GITHUB_PATH DD_TEST_RS_INSTALL_DOWNLOAD_URL="file://$work/path" "$script" --dir "$work/warn-bin"
contained "$work/err" "add $(cd "$work/warn-bin" && pwd) to PATH" "an install directory outside PATH is reported"
ok "adds the install directory to GITHUB_PATH, and reports one outside PATH"

echo 'all install script tests passed'
