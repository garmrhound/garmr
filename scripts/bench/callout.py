#!/usr/bin/env python3
"""A loopback policy callout for the bench: allows every request.

Prints "callout listening on 127.0.0.1:<port>" once bound (--port 0 lets
the system pick), then answers every POST with 200 {"decision": "allow"},
the garmr-callout/v1 allow answer, over HTTP/1.1 keep-alive. It reads and
discards the request body. Standard library only; no network beyond
loopback.
"""

import argparse
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ALLOW = b'{"decision": "allow"}'


class Allow(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    # The headers and the body go out in two writes. With Nagle's algorithm
    # on, Linux holds the body until the client's delayed ACK, about 40 ms
    # per answer, which the bench would charge to Garmr (as the stub found).
    disable_nagle_algorithm = True

    def do_POST(self):  # noqa: N802 (the stdlib's name)
        length = int(self.headers.get("content-length") or 0)
        self.rfile.read(length)
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(ALLOW)))
        self.end_headers()
        self.wfile.write(ALLOW)

    def log_message(self, *_):
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=0)
    args = parser.parse_args()
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Allow)
    server.daemon_threads = True
    print(f"callout listening on 127.0.0.1:{server.server_address[1]}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
