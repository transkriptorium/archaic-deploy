# source: archAIc printed-docs pipeline, runners/bne/services/layout_service.py, copied verbatim
"""Persistent PP-DocLayout_plus-L service (venv: paddleocr). Loaded once. Usage: layout_service.py <port>
POST /page body = page image bytes; header X-Page-Id. Exactly as layout_pass.py: PIL -> RGB, det.predict(BGR array, batch_size=1, layout_nms=True),
regions = [{label, score (4 dp), bbox (1 dp)}]. Returns JSON {W, H, seconds, regions}. GET /health."""
import sys, os, io, json, threading, time
os.environ.setdefault('FLAGS_gpu_memory_limit_mb', '12000')
from http.server import ThreadingHTTPServer, BaseHTTPRequestHandler
import numpy as np
from PIL import Image
from paddleocr import LayoutDetection
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from img_safe import open_rgb   # 21 Nov: tolerate slightly corrupt JPEGs (logged IMAGE_TRUNCATED_OK)
Image.MAX_IMAGE_PIXELS = None
PORT = int(sys.argv[1]); det = LayoutDetection(model_name='PP-DocLayout_plus-L', device='gpu:0'); LOCK = threading.Lock(); N = [0]


class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def _send(self, code, obj):
        b = json.dumps(obj).encode(); self.send_response(code); self.send_header('Content-Type', 'application/json'); self.send_header('Content-Length', str(len(b))); self.end_headers(); self.wfile.write(b)

    def do_GET(self):
        self._send(200, dict(ok=True, pages=N[0], port=PORT)) if self.path == '/health' else self._send(404, {})

    def do_POST(self):
        if self.path != '/page': return self._send(404, {})
        try:
            data = self.rfile.read(int(self.headers['Content-Length'])); im, _fmt, trunc = open_rgb(data, self.headers.get('X-Page-Id', '?')); W, H = im.size
            with LOCK:
                t = time.time(); res = det.predict(np.asarray(im)[:, :, ::-1].copy(), batch_size=1, layout_nms=True)[0]; s = time.time() - t; N[0] += 1
            regs = [dict(label=b['label'], score=round(float(b['score']), 4), bbox=[round(float(v), 1) for v in b['coordinate']]) for b in res['boxes']]
            self._send(200, dict(W=W, H=H, seconds=round(s, 3), regions=regs, truncated=trunc))
        except Exception as e:   # 20 Nov (Vicent): every 500 is logged with its exception (stderr -> svc_*.log)
            print(time.strftime('%Y-%m-%d %H:%M:%S'), 'LAYOUT_500', PORT, self.headers.get('X-Page-Id', '?'), repr(e)[:500], file=sys.stderr, flush=True)
            self._send(500, dict(error=repr(e)[:500]))


print('LAYOUT_SERVICE_READY', PORT, flush=True)
ThreadingHTTPServer(('127.0.0.1', PORT), H).serve_forever()
