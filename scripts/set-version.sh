#!/bin/sh
# Sets the workspace version, the version of every internal dependency and
# the workspace packages in Cargo.lock to one version, for example
# `scripts/set-version.sh 0.4.0`. The release pull request runs it through
# tagpr with TAGPR_NEXT_VERSION, because tagpr itself only rewrites the first
# version in Cargo.toml.
set -eu

version="${1:-${TAGPR_NEXT_VERSION:-}}"
version="${version#v}"
if ! printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'; then
  echo "usage: $0 X.Y.Z (or set TAGPR_NEXT_VERSION)" >&2
  exit 2
fi
cd "$(dirname "$0")/.."

export VERSION="$version"
perl -0pi -e 's/(\[workspace\.package\]\nversion = ")[^"]*/${1}$ENV{VERSION}/' Cargo.toml
perl -pi -e 's/^(ghusage(?:-[a-z]+)? = \{ version = ")[^"]*(", path = )/${1}$ENV{VERSION}${2}/' \
  Cargo.toml crates/*/Cargo.toml
perl -0pi -e 's/(\[\[package\]\]\nname = "ghusage(?:-[a-z]+)?"\nversion = ")[^"]*/${1}$ENV{VERSION}/g' Cargo.lock

stale=$(grep -nE '^ghusage(-[a-z]+)? = \{ version = "' Cargo.toml crates/*/Cargo.toml | grep -Fv "\"$version\"" || true)
if [ -n "$stale" ]; then
  printf 'internal dependencies left at another version:\n%s\n' "$stale" >&2
  exit 1
fi
