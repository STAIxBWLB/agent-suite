#!/usr/bin/env bash
set -euo pipefail

binary="${1:?path to asuite is required}"
mode="${ASUITE_MACOS_SIGNING:-auto}"
case "$mode" in
  unsigned) exit 0 ;;
  auto) if [[ -z "${APPLE_CERTIFICATE:-}" ]]; then exit 0; fi ;;
  required) ;;
  *) echo "ASUITE_MACOS_SIGNING must be auto, required or unsigned" >&2; exit 2 ;;
esac

for var in APPLE_TEAM_ID APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD KEYCHAIN_PASSWORD APPLE_API_KEY APPLE_API_KEY_ID APPLE_API_ISSUER_ID; do
  [[ -n "${!var:-}" ]] || { echo "$var is required for macOS signing" >&2; exit 1; }
done
[[ "$APPLE_TEAM_ID" =~ ^[A-Z0-9]{10}$ ]] ||
  { echo "Invalid APPLE_TEAM_ID" >&2; exit 1; }

umask 077
work="$(mktemp -d "${RUNNER_TEMP:?}/asuite-signing.XXXXXX")"
keychain="$work/signing.keychain-db"
cleanup() {
  security delete-keychain "$keychain" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
printf '%s' "$APPLE_CERTIFICATE" | base64 --decode > "$work/identity.p12"
security create-keychain -p "$KEYCHAIN_PASSWORD" "$keychain"
security unlock-keychain -p "$KEYCHAIN_PASSWORD" "$keychain"
security import "$work/identity.p12" -f pkcs12 -k "$keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$KEYCHAIN_PASSWORD" "$keychain" >/dev/null
identity="$(security find-identity -v -p codesigning "$keychain" | awk '/"Developer ID Application:/ {print $2}')"
[[ "$identity" =~ ^[[:xdigit:]]{40}$ ]] ||
  { echo "Expected exactly one Developer ID Application identity" >&2; exit 1; }

codesign --force --options runtime --timestamp --keychain "$keychain" --sign "$identity" "$binary"
codesign --verify --strict -R "=anchor apple generic and certificate leaf[subject.OU] = \"$APPLE_TEAM_ID\"" "$binary"
details="$(codesign -dv --verbose=4 "$binary" 2>&1)"
grep -E '^CodeDirectory .*flags=.*[(]runtime[)]' <<<"$details" >/dev/null
grep -E '^Timestamp=.' <<<"$details" >/dev/null
if grep -Ei '^Timestamp=(none|not set)' <<<"$details" >/dev/null; then
  echo "The signature lacks a secure timestamp" >&2
  exit 1
fi

case "$APPLE_API_KEY" in
  '-----BEGIN PRIVATE KEY-----'*) printf '%s' "$APPLE_API_KEY" > "$work/notary-key.p8" ;;
  *) printf '%s' "$APPLE_API_KEY" | tr -d '[:space:]' | base64 --decode > "$work/notary-key.p8" ;;
esac
grep -Fx -- '-----BEGIN PRIVATE KEY-----' "$work/notary-key.p8" >/dev/null
ditto -c -k --keepParent "$binary" "$work/asuite.zip"
xcrun notarytool submit "$work/asuite.zip" \
  --key "$work/notary-key.p8" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER_ID" \
  --wait --output-format json > "$work/notary-result.json"
jq -e '.status == "Accepted"' "$work/notary-result.json" >/dev/null
