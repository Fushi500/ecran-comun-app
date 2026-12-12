"""Development only: serves crates/ec-app/ui and ui-dev on 127.0.0.1 with the same
Content-Security-Policy the Android menu uses, so a page that needs inline styles or
scripts breaks here too. Usage: python3 serve.py [port], then open
http://127.0.0.1:8765/ui/quick.html?fake=quick (samples in fake.js)."""

import functools
import http.server
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
CSP = "default-src 'self'; frame-src 'none'; object-src 'none'"


class Handler(http.server.SimpleHTTPRequestHandler):
    def end_headers(self):
        self.send_header("Content-Security-Policy", CSP)
        self.send_header("Cache-Control", "no-store")
        super().end_headers()

    def log_message(self, *args):
        pass


def main():
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8765
    handler = functools.partial(Handler, directory=str(ROOT))
    with http.server.ThreadingHTTPServer(("127.0.0.1", port), handler) as server:
        print(f"http://127.0.0.1:{port}/ui/index.html?fake=window")
        server.serve_forever()


if __name__ == "__main__":
    main()
