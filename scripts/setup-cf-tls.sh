#!/data/data/com.termux/files/usr/bin/bash
# Automated Cloudflare DNS A-record (aa.example.com -> 3.3.3.3) + Let's Encrypt DNS-01 cert issuer
set -euo pipefail

DOMAIN="${1:-aa.example.com}"
VIRTUAL_IP="${2:-3.3.3.3}"
ZONE_NAME="${3:-example.com}"
TOKEN_FILE="${4:-/sdcard/Documents/cf_token.txt}"
CERT_OUT="/data/adb/tesla_aa_ksu/certs"

CF_Token="$(su -c "tr -d '\r\n ' < '$TOKEN_FILE'")"
if [ -z "$CF_Token" ]; then
  echo "ERROR: Could not read Cloudflare token from $TOKEN_FILE" >&2
  exit 1
fi
export CF_Token

echo "[1/3] Checking Cloudflare zone '$ZONE_NAME' and DNS permissions..."
ZONE_ID="$(curl -sS -H "Authorization: Bearer $CF_Token" \
  "https://api.cloudflare.com/client/v4/zones?name=$ZONE_NAME" \
  | python3 -c "import sys,json; d=json.load(sys.stdin); print(d['result'][0]['id'] if d.get('success') and d.get('result') else '')")"

if [ -z "$ZONE_ID" ]; then
  echo "ERROR: Could not find Cloudflare zone for $ZONE_NAME" >&2
  exit 1
fi

DNS_CHECK="$(curl -sS -H "Authorization: Bearer $CF_Token" \
  "https://api.cloudflare.com/client/v4/zones/$ZONE_ID/dns_records?name=$DOMAIN&type=A")"

if ! echo "$DNS_CHECK" | python3 -c "import sys,json; sys.exit(0 if json.load(sys.stdin).get('success') else 1)"; then
  echo "ERROR: Cloudflare token lacks 'Zone -> DNS -> Edit' permission for $ZONE_NAME!" >&2
  echo "Response: $DNS_CHECK" >&2
  exit 2
fi

REC_ID="$(echo "$DNS_CHECK" | python3 -c "import sys,json; r=json.load(sys.stdin).get('result',[]); print(r[0]['id'] if r else '')")"
PAYLOAD="{\"type\":\"A\",\"name\":\"$DOMAIN\",\"content\":\"$VIRTUAL_IP\",\"ttl\":120,\"proxied\":false}"

if [ -n "$REC_ID" ]; then
  echo "[1/3] Updating existing A record $DOMAIN -> $VIRTUAL_IP..."
  curl -sS -X PUT -H "Authorization: Bearer $CF_Token" -H "Content-Type: application/json" \
    --data "$PAYLOAD" "https://api.cloudflare.com/client/v4/zones/$ZONE_ID/dns_records/$REC_ID" \
    | python3 -c "import sys,json; d=json.load(sys.stdin); print('DNS update success:', d.get('success'))"
else
  echo "[1/3] Creating A record $DOMAIN -> $VIRTUAL_IP..."
  curl -sS -X POST -H "Authorization: Bearer $CF_Token" -H "Content-Type: application/json" \
    --data "$PAYLOAD" "https://api.cloudflare.com/client/v4/zones/$ZONE_ID/dns_records" \
    | python3 -c "import sys,json; d=json.load(sys.stdin); print('DNS create success:', d.get('success'))"
fi

echo "[2/3] Ensuring acme.sh (with dns_cf) is installed..."
ACME_HOME="$HOME/.acme.sh"
if [ ! -x "$ACME_HOME/acme.sh" ] || [ ! -f "$ACME_HOME/dnsapi/dns_cf.sh" ]; then
  ACME_SRC="$HOME/tesla-aa-ksu/.acme-src"
  rm -rf "$ACME_SRC"
  git clone --depth 1 https://github.com/acmesh-official/acme.sh.git "$ACME_SRC" >/dev/null 2>&1
  (cd "$ACME_SRC" && ./acme.sh --install --home "$ACME_HOME" --nocron --accountemail "admin@$ZONE_NAME" >/dev/null)
  rm -rf "$ACME_SRC"
fi

echo "[3/3] Issuing Let's Encrypt TLS certificate via Cloudflare DNS-01 for $DOMAIN..."
"$ACME_HOME/acme.sh" --set-default-ca --server letsencrypt
"$ACME_HOME/acme.sh" --issue --dns dns_cf -d "$DOMAIN" --keylength ec-256 --force

TMP_CERT="$HOME/tesla-aa-ksu/.tmp_certs"
mkdir -p "$TMP_CERT"
"$ACME_HOME/acme.sh" --install-cert -d "$DOMAIN" --ecc \
  --fullchain-file "$TMP_CERT/fullchain.pem" \
  --key-file "$TMP_CERT/privkey.pem"

su -c "mkdir -p '$CERT_OUT' && cp '$TMP_CERT/fullchain.pem' '$CERT_OUT/fullchain.pem' && cp '$TMP_CERT/privkey.pem' '$CERT_OUT/privkey.pem' && chmod 600 '$CERT_OUT/privkey.pem' && chmod 644 '$CERT_OUT/fullchain.pem'"
rm -rf "$TMP_CERT"

echo "SUCCESS! Real Let's Encrypt certificate installed at $CERT_OUT for https://$DOMAIN ($VIRTUAL_IP)"
