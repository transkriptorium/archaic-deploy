# source: archAIc printed-docs pipeline, runners/bne/services/tatr_service.py, copied verbatim
"""Persistent Table Transformer (TATR v1.1-all, zero-shot) structure service (venv: tables). Loaded once. Usage: tatr_service.py <port> [model]
POST /table body = table crop image bytes; header X-Page-Id. TATR repo resize MaxResize(1000), threshold 0.5. Returns {W, H, seconds, dets:[{label, score, box}]}.
GET /health. Every 500 is logged with its exception (stderr)."""
import sys, os, io, json, time, threading
from http.server import ThreadingHTTPServer, BaseHTTPRequestHandler
import torch
from PIL import Image
from transformers import AutoImageProcessor, TableTransformerForObjectDetection, TableTransformerConfig
from huggingface_hub import hf_hub_download
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from img_safe import open_rgb
PORT = int(sys.argv[1]); NAME = sys.argv[2] if len(sys.argv) > 2 else 'microsoft/table-transformer-structure-recognition-v1.1-all'
cd = json.load(open(hf_hub_download(NAME, 'config.json')))
if cd.get('dilation') is None: cd['dilation'] = False   # v1.1 config has null; transformers 5.x needs a bool (DETR default)
PROC = AutoImageProcessor.from_pretrained(NAME); MODEL = TableTransformerForObjectDetection.from_pretrained(NAME, config=TableTransformerConfig(**cd)).to('cuda').eval()
LOCK = threading.Lock(); N = [0]


class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def _send(self, code, obj):
        b = json.dumps(obj).encode(); self.send_response(code); self.send_header('Content-Type', 'application/json'); self.send_header('Content-Length', str(len(b))); self.end_headers(); self.wfile.write(b)

    def do_GET(self):
        self._send(200, dict(ok=True, tables=N[0], port=PORT, model=NAME)) if self.path == '/health' else self._send(404, {})

    def do_POST(self):
        if self.path != '/table': return self._send(404, {})
        try:
            data = self.rfile.read(int(self.headers['Content-Length'])); im, _f, trunc = open_rgb(data, self.headers.get('X-Page-Id', '?'))
            with LOCK, torch.no_grad():
                t = time.time(); inp = PROC(images=im, size={'shortest_edge': 1000, 'longest_edge': 1000}, return_tensors='pt').to('cuda'); o = MODEL(**inp)
                det = PROC.post_process_object_detection(o, threshold=0.5, target_sizes=[im.size[::-1]])[0]; s = time.time() - t; N[0] += 1
            dets = [dict(label=MODEL.config.id2label[int(l)], score=round(float(sc), 4), box=[round(float(v), 1) for v in b]) for sc, l, b in zip(det['scores'], det['labels'], det['boxes'])]
            self._send(200, dict(W=im.size[0], H=im.size[1], seconds=round(s, 3), dets=dets, truncated=trunc))
        except Exception as e:
            print(time.strftime('%Y-%m-%d %H:%M:%S'), 'TATR_500', PORT, self.headers.get('X-Page-Id', '?'), repr(e)[:500], file=sys.stderr, flush=True)
            self._send(500, dict(error=repr(e)[:500]))


print('TATR_SERVICE_READY', PORT, NAME, flush=True)
ThreadingHTTPServer(('127.0.0.1', PORT), H).serve_forever()
