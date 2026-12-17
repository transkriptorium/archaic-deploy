"""Baseline line segmentation of a page with kraken's default blla model (CPU).
POST /page (image body, optional X-Page-Id) -> {"lines":[{"polygon":[[x,y],...],"baseline":[[x,y],...]}]}; GET /health.
Usage: python -I server.py <port>
Env: KR_BL_TOL (default 3: kraken's own baseline simplification tolerance; lower keeps curves),
     KR_PAGE_S (default 180: seconds per attempt; a page that times out is retried once at half size, coordinates scaled back),
     KR_DEVICE (default cpu),
     KR_PARTS (default 10: worker processes sharing the port, each segmenting one page at a time),
     KR_THREADS (default 4: torch threads per worker)."""
import io
import json
import os
import signal
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

from kraken import blla
from kraken.lib import segmentation
from PIL import Image

Image.MAX_IMAGE_PIXELS = None
TOL = float(os.environ.get("KR_BL_TOL", "3"))
PAGE_S = int(os.environ.get("KR_PAGE_S", "180"))
DEVICE = os.environ.get("KR_DEVICE", "cpu")
PARTS = int(os.environ.get("KR_PARTS", "10"))
THREADS = int(os.environ.get("KR_THREADS", "4"))

if TOL != 3:  # blla calls approximate_polygon(c, 3); 3 is kraken's own value, so swap it only for that call
    _ap = segmentation.approximate_polygon
    segmentation.approximate_polygon = lambda c, t: _ap(c, TOL if t == 3 else t)


class PageTimeout(Exception):
    pass


def _alarm(*_):
    raise PageTimeout()


def lines_of(im):
    """Lines as ints (truncated); lines without a boundary or a two-point baseline are dropped; None when both attempts time out."""
    signal.signal(signal.SIGALRM, _alarm)
    for scale in (1, 2):
        signal.alarm(PAGE_S)
        try:
            seg = blla.segment(im if scale == 1 else im.resize((im.width // 2, im.height // 2)), device=DEVICE)
            break
        except PageTimeout:
            print(f"KR_TIMEOUT scale=1/{scale}", flush=True)
        finally:
            signal.alarm(0)
    else:
        return None
    pt = lambda pts: [[int(x * scale), int(y * scale)] for x, y in pts]
    return [{"polygon": pt(ln.boundary), "baseline": pt(ln.baseline)} for ln in seg.lines if ln.boundary and ln.baseline and len(ln.baseline) >= 2]


class Handler(BaseHTTPRequestHandler):
    def _send(self, code, body, page_id=None):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        if page_id:
            self.send_header("X-Page-Id", page_id)
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self._send(200, {"ok": True}) if self.path == "/health" else self._send(404, {"error": "not found"})

    def do_POST(self):
        if self.path != "/page":
            return self._send(404, {"error": "not found"})
        pid = self.headers.get("X-Page-Id")
        try:
            im = Image.open(io.BytesIO(self.rfile.read(int(self.headers.get("Content-Length", 0))))).convert("RGB")
        except Exception as e:
            return self._send(400, {"error": f"not an image: {e}"}, pid)
        lines = lines_of(im)
        if lines is None:
            return self._send(504, {"error": f"segmentation exceeded {PAGE_S}s at full and half size"}, pid)
        self._send(200, {"lines": lines}, pid)


if __name__ == "__main__":
    import torch

    torch.set_num_threads(THREADS)
    srv = HTTPServer(("0.0.0.0", int(sys.argv[1])), Handler)
    for _ in range(PARTS - 1):  # fork after bind: the workers share the listening socket
        if os.fork() == 0:
            break
    srv.serve_forever()
