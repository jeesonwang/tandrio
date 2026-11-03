"""Controlled TLS consent resource for Rust lifecycle tests; no provider login."""
import http.server
import ssl
import sys
import urllib.request

if sys.argv[1] == "server":
    cert, key, log = sys.argv[2:]
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass
        def record(self, text):
            with open(log, "a", encoding="utf-8") as stream:
                stream.write(text + "\n")
        def respond(self, text):
            body = text.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        def do_GET(self):
            if self.path != "/consent":
                self.send_error(404)
                return
            self.record("GET")
            self.respond('<form method="post"><button name="approve" value="yes">Consent</button></form>')
        def do_POST(self):
            body = self.rfile.read(min(int(self.headers.get("Content-Length", "0")), 1024))
            if self.path != "/consent" or body != b"approve=yes":
                self.send_error(400)
                return
            self.record("POST consent")
            self.respond("Consent recorded; no credential issued.")
    server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    server.socket = context.wrap_socket(server.socket, server_side=True)
    print(server.server_port, flush=True)
    server.serve_forever()
else:
    url, cert = sys.argv[2:]
    context = ssl.create_default_context(cafile=cert)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=context))
    with opener.open(url, timeout=5) as response:
        assert response.status == 200 and b"Consent" in response.read()
    request = urllib.request.Request(url, data=b"approve=yes", method="POST")
    with opener.open(request, timeout=5) as response:
        assert response.status == 200 and b"no credential issued" in response.read()
