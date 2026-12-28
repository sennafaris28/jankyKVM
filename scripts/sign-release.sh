#!/usr/bin/env bash
# Sign a published jankyKVM release, so `jankykvm update` accepts it.
#
#   scripts/sign-release.sh v0.1.9 [path/to/minisign.key]
#
# Run it on your own machine, after the GitHub build is green. It downloads
# the archives, checks they came from the commit you tagged, signs them
# (minisign asks for the key's password itself), checks the signatures
# against the key in this repo, and uploads the .minisig files.
# The key never leaves this machine: don't put it in the repo or in GitHub.
set -euo pipefail
cd "$(dirname "$0")/.."

repo=sennafaris28/jankyKVM
pub=$PWD/crates/update/release-key.pub
tag=${1:?usage: scripts/sign-release.sh vX.Y.Z [secret key file]}
key=${2:-$HOME/.minisign/minisign.key}

[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "not a release tag: $tag" >&2; exit 1; }
for t in gh minisign sha256sum; do
  command -v "$t" >/dev/null || { echo "$t isn't installed" >&2; exit 1; }
done
[[ -f $key ]] || { echo "no secret key at $key" >&2; exit 1; }
key=$(realpath "$key")
# RW = Ed25519, U0w..U0z = SLH-DSA (what minisign 2 makes; needs minisign 2).
grep -qE '^(RW|U0[w-z])' "$pub" || { echo "$pub still holds the placeholder" >&2; exit 1; }

# What GitHub built must be what this checkout tagged.
mine=$(git rev-parse --verify "refs/tags/$tag^{commit}")
theirs=$(gh api "repos/$repo/commits/$tag" --jq .sha)
built=$(gh run list --repo "$repo" --workflow release.yml --branch "$tag" --limit 1 \
  --json headSha,conclusion --jq '.[0] | .headSha + " " + .conclusion')
if [[ $theirs != "$mine" || $built != "$mine success" ]]; then
  echo "STOP: $tag is $mine here, $theirs on GitHub, last build: ${built:-none}" >&2
  exit 1
fi

dir=$(mktemp -d)
trap 'cd / && rm -rf "$dir"' EXIT
gh release download "$tag" --repo "$repo" --dir "$dir" --pattern "jankykvm-$tag-*.tar.gz" \
  --pattern "jankykvm-$tag-*.zip" --pattern SHA256SUMS
(cd "$dir" && sha256sum -c SHA256SUMS)

# Work inside the folder: minisign 2 on Windows signs the path as given, and
# the updater needs the bare file name (a full path would also leak).
cd "$dir"
files=(jankykvm-"$tag"-*)
echo "Signing ${#files[@]} archives of $tag (commit ${mine:0:12})."
# Signs each file separately; the signed comment holds its name.
minisign -S -s "$key" -m "${files[@]}"
for f in "${files[@]}"; do
  # minisign 2 names SLH-DSA signatures .minisig2; the updater looks for .minisig.
  [[ ! -f $f.minisig2 ]] || mv "$f.minisig2" "$f.minisig"
  minisign -V -q -p "$pub" -x "$f.minisig" -m "$f"
  # The updater needs the exact file name in the signed comment.
  grep -qF "file:$f"$'\t' "$f.minisig" || { echo "no file name in $f.minisig" >&2; exit 1; }
done
gh release upload "$tag" "${files[@]/%/.minisig}" --repo "$repo" --clobber
echo "Done: \`jankykvm update\` now offers $tag."
