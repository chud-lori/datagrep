#!/usr/bin/env bash
#
# Create the self-signed code-signing certificate `ui/macos/build-app.sh` signs with.
#
# macOS keys keychain "Always Allow" to the app's code signature. An
# ad-hoc signature changes on every build, so each update asks for the
# login password again. A fixed certificate keeps the identity stable.
#
# Run once. Idempotent: does nothing when the certificate already exists.
#
# Usage:
#   ./scripts/macos-signing-cert.sh              # add to the login keychain
#   ./scripts/macos-signing-cert.sh signing.p12  # also save a .p12 for the CI secret
#
# Env knobs:
#   DATAGREP_SIGN_IDENTITY=... certificate name (default "datagrep-dev")
#   KEYCHAIN=...        target keychain (default: login keychain)
set -euo pipefail

NAME="${DATAGREP_SIGN_IDENTITY:-datagrep-dev}"
KEYCHAIN="${KEYCHAIN:-$HOME/Library/Keychains/login.keychain-db}"
P12_OUT="${1:-}"

if security find-certificate -c "$NAME" "$KEYCHAIN" >/dev/null 2>&1; then
  echo "✓ '$NAME' already in $KEYCHAIN — nothing to do."
  exit 0
fi

TMP=$(mktemp -d "${TMPDIR:-/tmp}/datagrep-signing.XXXXXX")
trap 'rm -rf "$TMP"' EXIT

cat > "$TMP/cert.cnf" <<EOF
[req]
distinguished_name = dn
prompt = no
x509_extensions = ext
[dn]
CN = $NAME
[ext]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
EOF

# /usr/bin/openssl (LibreSSL) writes a .p12 that `security import` accepts; OpenSSL 3 needs -legacy.
/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 7300 -sha256 \
  -config "$TMP/cert.cnf" -keyout "$TMP/key.pem" -out "$TMP/cert.pem" 2>/dev/null
PASS=$(/usr/bin/openssl rand -hex 16)
/usr/bin/openssl pkcs12 -export -name "$NAME" -inkey "$TMP/key.pem" -in "$TMP/cert.pem" \
  -passout "pass:$PASS" -out "$TMP/signing.p12"

security import "$TMP/signing.p12" -k "$KEYCHAIN" -P "$PASS" -T /usr/bin/codesign >/dev/null
echo "✓ Created '$NAME' in $KEYCHAIN"

if [ -n "$P12_OUT" ]; then
  cp "$TMP/signing.p12" "$P12_OUT"
  chmod 600 "$P12_OUT"
  echo "✓ Saved $P12_OUT (password: $PASS)"
  echo "  Store both as GitHub secrets, then delete the file:"
  echo "    base64 -i $P12_OUT | gh secret set MACOS_CERT_P12 --repo chud-lori/datagrep"
  echo "    gh secret set MACOS_CERT_PASSWORD --repo chud-lori/datagrep --body '$PASS'"
fi
