#!/bin/sh
# Describes and signs the packages of a release (ADR-064):
# RELEASE_KEY_FILE=key.pem scripts/sign-release.sh <directory with the packages>
#
# Writes atlas-release.json and atlas-release.json.sig next to them.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
version=$(cat "$root/VERSION")
public=${RELEASE_PUBLIC_KEY_FILE:-$root/crates/atlas-core/data/release-key.pem}
: "${RELEASE_KEY_FILE:?names the file with the private key}"
cd "${1:?usage: $0 <directory with the packages>}"

manifest=atlas-release.json
separator=
{
    printf '{\n  "version": "%s",\n  "packages": [' "$version"
    for file in "atlas_$version"-*_amd64.deb "atlas-store-$version"-*.x86_64.rpm; do
        if [ ! -f "$file" ]; then
            echo "error: $file is missing" >&2
            exit 1
        fi
        printf '%s\n    {"name": "%s", "arch": "x86_64", "size": %s, "sha256": "%s"}' \
            "$separator" "$file" "$(stat -c %s "$file")" "$(sha256sum "$file" | cut -d' ' -f1)"
        separator=,
    done
    printf '\n  ]\n}\n'
} >"$manifest"

openssl pkeyutl -sign -rawin -inkey "$RELEASE_KEY_FILE" -in "$manifest" -out "$manifest.sig"
# Atlas would refuse a release signed with any other key than the one it knows.
openssl pkeyutl -verify -rawin -pubin -inkey "$public" -in "$manifest" -sigfile "$manifest.sig"
