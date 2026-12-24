#!/usr/bin/env bash
# TRIAL ONLY, never merged: GitHub's release storage answers HTTP 504 here.
# The host's name is pointed at a local TLS server that curl trusts.
set -euo pipefail
host=release-assets.githubusercontent.com
d="$RUNNER_TEMP/outage"
mkdir -p "$d"
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=$host" \
    -addext "subjectAltName=DNS:$host" -keyout "$d/key.pem" -out "$d/cert.pem" 2>/dev/null
cat > "$d/server.py" <<'PY'
import http.server, ssl, sys
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(504)
        self.send_header("Content-Length", "0")
        self.end_headers()
    do_HEAD = do_GET
s = http.server.ThreadingHTTPServer(("127.0.0.1", 443), H)
c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
c.load_cert_chain(sys.argv[1], sys.argv[2])
s.socket = c.wrap_socket(s.socket, server_side=True)
s.serve_forever()
PY
sudo nohup python3 "$d/server.py" "$d/cert.pem" "$d/key.pem" > "$RUNNER_TEMP/outage.log" 2>&1 < /dev/null &
echo "127.0.0.1 $host" | sudo tee -a /etc/hosts
roots=/etc/ssl/certs/ca-certificates.crt
[ -f "$roots" ] || roots=/etc/ssl/cert.pem
cat "$roots" "$d/cert.pem" > "$d/bundle.pem"
echo "CURL_CA_BUNDLE=$d/bundle.pem" >> "$GITHUB_ENV"
for _ in 1 2 3 4 5 6 7 8 9 10; do
    code="$(CURL_CA_BUNDLE="$d/bundle.pem" curl -s -o /dev/null -w '%{http_code}' "https://$host/" || true)"
    [ "$code" = 504 ] && { echo "$host answers 504"; exit 0; }
    sleep 1
done
echo "$host answered $code, not 504" >&2
exit 1
