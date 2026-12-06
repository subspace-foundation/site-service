#!/usr/bin/env bash
# Packages a built site-service binary as a release asset: refuses unless the tag is the crate's version,
# then writes OUT_DIR/site-service-<tag>-<target> and its .sha256 ("<sha256>  <file name>", the format
# `sha256sum -c` reads). The release workflow (.github/workflows/release.yml) runs it; you can run it
# yourself to check a tag before pushing it.
#
#   deploy/package-release.sh <tag, e.g. v0.1.0> <target triple> <built binary> <out dir>
#   deploy/package-release.sh --check <tag>      (only the version check, before building)
set -euo pipefail
usage() { echo "usage: package-release.sh TAG TARGET BINARY OUT_DIR | --check TAG" >&2; exit 2; }
check=0
if [ "${1:-}" = --check ]; then [ $# -eq 2 ] || usage; check=1; tag=$2
else [ $# -eq 4 ] || usage; tag=$1 target=$2 bin=$3 out=$4; fi

version=$(cargo metadata --no-deps --format-version 1 --locked |
  python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "site-service"))')
if [ "$tag" != "v$version" ]; then
  echo "refused: the tag $tag is not the crate's version (site-service $version, so the tag must be v$version)" >&2
  exit 1
fi
if [ "$check" = 1 ]; then echo "the tag $tag is the crate's version"; exit 0; fi
[[ -f "$bin" && -x "$bin" ]] || { echo "refused: no built binary at $bin" >&2; exit 1; }

asset=site-service-$tag-$target
mkdir -p "$out"
cp "$bin" "$out/$asset"
chmod 755 "$out/$asset"
if command -v sha256sum >/dev/null; then sum=$(sha256sum "$out/$asset"); else sum=$(shasum -a 256 "$out/$asset"); fi
printf '%s  %s\n' "${sum%% *}" "$asset" > "$out/$asset.sha256"
echo "$out/$asset"
echo "$out/$asset.sha256: $(cat "$out/$asset.sha256")"
