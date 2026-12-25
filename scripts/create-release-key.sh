#!/bin/sh
# Creates the key pair that signs Atlas releases (ADR-064). Run once.
#
# The private key stays outside the repository; its public half is written
# into the source. Installed copies of Atlas only accept updates signed with
# this key, so a lost private key means they can never update again.
set -eu

cd "$(dirname "$0")/.."
public=crates/atlas-core/data/release-key.pem
dir=${XDG_CONFIG_HOME:-$HOME/.config}/atlas-release
private=$dir/key.pem

if [ -e "$private" ]; then
    echo "error: $private already exists" >&2
    exit 1
fi
if grep -q "BEGIN PUBLIC KEY" "$public"; then
    echo "error: $public already holds a key; installed copies of Atlas rely on it" >&2
    exit 1
fi

umask 077
mkdir -p "$dir"
openssl genpkey -algorithm ed25519 -out "$private"
pem=$(openssl pkey -in "$private" -pubout)
{
    echo "# Public half of the key that signs Atlas releases (ADR-064)."
    echo "# Do not replace: installed copies of Atlas only trust this one."
    echo "$pem"
} >"$public"

echo "Private key: $private"
echo "1. Keep a copy of it somewhere safe and offline."
echo "2. Add its content to the GitHub repository as the Actions secret RELEASE_KEY."
