#!/usr/bin/env bash
# Build and publish TailVoice releases.
#
# Default (GitHub Actions): tag the current commit, then let CI build Linux
# and Windows binaries and publish them to a GitHub Release.
#   ./scripts/release.sh [VERSION] [--no-watch]
#
# Local: build this machine only and put the archive in dist/.
#   ./scripts/release.sh [VERSION] --local [--publish-local]
#
# VERSION defaults to the version in Cargo.toml / tauri.conf.json.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

usage() {
  sed -n '2,11p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

VERSION=""
LOCAL=0
PUBLISH_LOCAL=0
WATCH=1

while (($#)); do
  case "$1" in
    --local) LOCAL=1 ;;
    --publish-local) PUBLISH_LOCAL=1 ;;
    --no-watch) WATCH=0 ;;
    -h|--help) usage; exit 0 ;;
    -*) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    *) VERSION="${1#v}" ;;
  esac
  shift
done

CARGO_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
TAURI_VERSION="$(sed -n 's/.*"version": "\([^"]*\)".*/\1/p' tauri.conf.json | head -n1)"
VERSION="${VERSION:-$CARGO_VERSION}"
TAG="v$VERSION"

if ((PUBLISH_LOCAL && !LOCAL)); then
  echo "--publish-local requires --local" >&2
  exit 2
fi

if [[ "$VERSION" != "$CARGO_VERSION" || "$VERSION" != "$TAURI_VERSION" ]]; then
  echo "Version mismatch: requested=$VERSION Cargo.toml=$CARGO_VERSION tauri.conf.json=$TAURI_VERSION" >&2
  echo "Bump both files, commit, then run this script again." >&2
  exit 1
fi

command -v cargo >/dev/null || { echo "cargo is required" >&2; exit 1; }
if ((!LOCAL || PUBLISH_LOCAL)); then
  command -v gh >/dev/null || { echo "GitHub CLI (gh) is required" >&2; exit 1; }
  gh auth status >/dev/null 2>&1 || { echo "Run: gh auth login" >&2; exit 1; }
fi

package_local() {
  mkdir -p dist
  case "$(uname -s)" in
    Linux)
      cargo build --release
      local out="dist/tailvoice-linux-$(uname -m).tar.gz"
      tar -czf "$out" -C target/release tailvoice
      printf '%s\n' "$out"
      ;;
    MINGW*|MSYS*|CYGWIN*)
      cargo build --release
      local out="dist/tailvoice-windows-$(uname -m).zip"
      powershell.exe -NoProfile -Command \
        "Compress-Archive -Path 'target/release/tailvoice.exe' -DestinationPath '$out' -Force"
      printf '%s\n' "$out"
      ;;
    *)
      echo "Local packaging is only implemented for Linux and Windows." >&2
      exit 1
      ;;
  esac
}

if ((LOCAL)); then
  if [[ -n "$(git status --porcelain)" ]]; then
    if ((PUBLISH_LOCAL)); then
      echo "Refusing --publish-local from a dirty working tree." >&2
      echo "Commit your changes first, or omit --publish-local to only build." >&2
      exit 1
    fi
    echo "Warning: building from a dirty working tree (local artifact only)." >&2
  fi

  ASSET="$(package_local)"
  echo "Built $ASSET"

  if ((PUBLISH_LOCAL)); then
    BRANCH="$(git branch --show-current)"
    if [[ -z "$BRANCH" ]] || ! git merge-base --is-ancestor HEAD "origin/$BRANCH"; then
      echo "Push your current commit before publishing a release." >&2
      exit 1
    fi
    REPO="$(gh repo view --json nameWithOwner --jq .nameWithOwner)"
    if gh release view "$TAG" >/dev/null 2>&1; then
      gh release upload "$TAG" "$ASSET" --clobber
    else
      gh release create "$TAG" "$ASSET" \
        --title "TailVoice $TAG" --generate-notes --target "$(git rev-parse HEAD)"
    fi
    echo "Release: https://github.com/$REPO/releases/tag/$TAG"
  fi
  exit 0
fi

if [[ -n "$(git status --porcelain)" ]]; then
  echo "Working tree is dirty. Commit and push before releasing so CI builds exactly what is tagged." >&2
  exit 1
fi

git fetch --tags --force origin

if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null \
  || git ls-remote --exit-code --tags origin "$TAG" >/dev/null 2>&1; then
  echo "Tag $TAG already exists. Bump the version or choose another tag." >&2
  exit 1
fi

BRANCH="$(git branch --show-current)"
if [[ -z "$BRANCH" ]]; then
  echo "Check out a branch before releasing." >&2
  exit 1
fi
if ! git merge-base --is-ancestor HEAD "origin/$BRANCH"; then
  echo "HEAD is not pushed to origin/$BRANCH. Run git push first." >&2
  exit 1
fi

git tag -a "$TAG" -m "TailVoice $TAG"
git push origin "$TAG"

REPO="$(gh repo view --json nameWithOwner --jq .nameWithOwner)"
echo "Pushed $TAG. GitHub Actions is building Linux and Windows..."

if ((WATCH)); then
  RUN_ID=""
  for _ in $(seq 1 45); do
    RUN_ID="$(gh run list --workflow release.yml --limit 30 \
      --json databaseId,headBranch \
      --jq ".[] | select(.headBranch == \"$TAG\") | .databaseId" | head -n1 || true)"
    [[ -n "$RUN_ID" ]] && break
    sleep 2
  done
  if [[ -z "$RUN_ID" ]]; then
    echo "Could not find the workflow run yet: https://github.com/$REPO/actions" >&2
    exit 0
  fi
  gh run watch "$RUN_ID" --exit-status || {
    echo "Release workflow failed: https://github.com/$REPO/actions/runs/$RUN_ID" >&2
    exit 1
  }
fi

echo "Release: https://github.com/$REPO/releases/tag/$TAG"
