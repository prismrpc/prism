#!/usr/bin/env bash
# Checks that every file has the version of Cargo.toml. A merge into main releases this version.
set -euo pipefail
cd "$(dirname "$0")/../.."

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
failed=0

check() { # file, text that has to be in it
  if ! grep -qF -- "$2" "$1"; then
    echo "$1 does not contain: $2"
    failed=1
  fi
}

for crate in prism-core server cli; do
  if ! grep -A1 "^name = \"$crate\"$" Cargo.lock | grep -qxF "version = \"$version\""; then
    echo "Cargo.lock has another version of $crate"
    failed=1
  fi
done
check Dockerfile "org.opencontainers.image.version=\"$version\""
check docker/docker-compose.prod.yml "\${PRISM_VERSION:-$version}"
check CHANGELOG.md "## [Version $version](https://github.com/prismrpc/prism/releases/tag/v$version)"

others=$(grep -nE 'ghcr\.io/prismrpc/prism:[0-9]|releases/download/v[0-9]' docs/deployment.md \
  | grep -vF -e "prism:$version" -e "download/v$version/" || true)
if [ -n "$others" ]; then
  echo "docs/deployment.md has another version:"
  echo "$others"
  failed=1
fi

[ "$failed" = 0 ] && echo "Every file has version $version"
exit "$failed"
