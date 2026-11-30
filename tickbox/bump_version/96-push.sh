#!/usr/bin/env bash
set -euo pipefail
VERSION="$(awk '/^version/ {print $3}' Cargo.toml | head -1 | sed 's/"//g')"
# A remote release tag means all workspace crates have been published.
tag="v${VERSION}"
git push --atomic origin HEAD:refs/heads/main "refs/tags/${tag}:refs/tags/${tag}"
if [[ -n ${GITHUB_OUTPUT:-} ]]; then
    printf 'tag=%s\n' "$tag" >> "$GITHUB_OUTPUT"
fi
