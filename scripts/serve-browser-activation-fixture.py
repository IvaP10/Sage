#!/usr/bin/env python3
"""Serve a loopback-only real-DOM fixture using the current production page operation."""

import argparse
import hashlib
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=0)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    source = (root / "integrations/browser/background.js").read_text()
    entry = "export async function pageOperation("
    if source.count(entry) != 1:
        raise SystemExit("The production page operation entry point was not found uniquely")
    module = source[source.index(entry):].encode()
    fixture = (root / "integrations/browser/fixtures/control-activation.html").read_bytes()
    source_info = json.dumps({"source_sha256": hashlib.sha256(source.encode()).hexdigest()}).encode()
    routes = {
        "/": ("text/html; charset=utf-8", fixture),
        "/page-operation.js": ("text/javascript; charset=utf-8", module),
        "/source-info.json": ("application/json", source_info),
    }

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            response = routes.get(self.path)
            if response is None:
                self.send_error(404)
                return
            content_type, payload = response
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Security-Policy", "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'")
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, format, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print(f"http://127.0.0.1:{server.server_port}/", flush=True)
    print(f"Production source SHA-256: {json.loads(source_info)['source_sha256']}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
