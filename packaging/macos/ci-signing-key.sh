#!/bin/sh
# On GitHub's macOS runner: puts the "Agentloft Releases" certificate in a
# keychain of its own and names it in AGENTLOFT_SIGN_IDENTITY for the steps
# after this one. Without the secrets (a fork) builds are signed ad hoc.
# Why releases need it, and what to do if the key is lost: CONTRIBUTING.md.
set -eu
if [ -z "${MAC_SIGNING_KEY:-}" ]; then
  echo "No signing key here: this build is signed ad hoc."
  exit 0
fi
umask 077
keychain="$RUNNER_TEMP/agentloft-signing.keychain-db"
p12="$RUNNER_TEMP/agentloft-signing.p12"
trap 'rm -f "$p12"' EXIT
pass=$(/usr/bin/openssl rand -hex 24)
printf %s "$MAC_SIGNING_KEY" | /usr/bin/openssl base64 -d -A > "$p12"
security create-keychain -p "$pass" "$keychain"
security set-keychain-settings -lut 3600 "$keychain"
security unlock-keychain -p "$pass" "$keychain"
security import "$p12" -k "$keychain" -P "$MAC_SIGNING_PASSWORD" -T /usr/bin/codesign >/dev/null
# Without this, codesign asks in a dialog nobody is there to answer.
security set-key-partition-list -S apple-tool:,apple: -s -k "$pass" "$keychain" >/dev/null
security list-keychains -d user -s "$keychain" login.keychain-db
hash=$(security find-certificate -c "Agentloft Releases" -Z "$keychain" | awk '/SHA-1 hash/ {print $3; exit}')
if [ -z "$hash" ]; then
  echo "::error::MAC_SIGNING_KEY has no 'Agentloft Releases' certificate"
  exit 1
fi
echo "AGENTLOFT_SIGN_IDENTITY=$hash" >> "$GITHUB_ENV"
echo "Signing with 'Agentloft Releases' ($hash)."
