# source: archAIc printed-docs pipeline, runners/bne/services/pero_service.py, copied verbatim
# edited: private default paths replaced by env
"""Persistent PERO service (venv: pero). One process = one PERO model, loaded once. Usage: pero_service.py <port>
POST /page  body = the page image bytes as stored in the parquet; header X-Page-Id. Per request, exactly as run_bne3.py: PIL -> RGB -> BGR array,
pero_state reset (ParseNet last_downsample + random/np seeding), PageParser.process_page, to_altoxml, add_polygons.
Returns JSON {alto: str (PERO ALTO with polygons), W, H, format, raw: {line_id: transcription}, ids: [line ids in PERO order with text]}.
GET /health -> {"ok": true, "pages": n}. Requests are served one at a time per process (the model is not thread-safe)."""
import sys, os, io, json, threading, tempfile, configparser, time, gc, ctypes
# 24 Nov (RAM incident: 8403 grew to 204 GB RSS): one HTTP thread per request + glibc per-thread malloc arenas fragment the heap with page-size
# buffers. Few arenas (re-exec once with MALLOC_ARENA_MAX=2), gc + malloc_trim after every page, and an RSS guard: above PERO_RSS_MAX_GB the
# service re-execs itself (same PID, model reloaded) right after answering, between requests; clients retry while it reloads.
if os.environ.get('MALLOC_ARENA_MAX') is None:
    os.environ['MALLOC_ARENA_MAX'] = '2'; os.execv(sys.executable, sys.orig_argv)
RSS_MAX = float(os.environ.get('PERO_RSS_MAX_GB', '30')) * 1024 ** 3
_LIBC = ctypes.CDLL('libc.so.6')


def _rss():
    return int(open('/proc/self/statm').read().split()[1]) * os.sysconf('SC_PAGE_SIZE')
HERE = os.path.dirname(os.path.abspath(__file__)); BNE = os.path.dirname(HERE); sys.path.insert(0, os.path.dirname(BNE)); sys.path.insert(0, BNE)
from http.server import ThreadingHTTPServer, BaseHTTPRequestHandler
import numpy as np, torch
from PIL import Image
from pero_ocr.document_ocr.page_parser import PageParser
from img_safe import open_rgb   # 21 Nov: tolerate slightly corrupt JPEGs (logged IMAGE_TRUNCATED_OK)
from pero_ocr.core.layout import PageLayout
from alto_poly import add_polygons
from pero_state import make_reset
Image.MAX_IMAGE_PIXELS = None
PORT = int(sys.argv[1]); MD = os.environ['PRINTAIC_ROOT'] + '/models/pero/pero_eu_cz_print_newspapers_2022-09-26'
cfg = configparser.ConfigParser(); cfg.read(f'{MD}/config.ini'); pp = PageParser(cfg, config_path=MD, device=torch.device('cuda:0')); reset = make_reset(pp)
LOCK = threading.Lock(); N = [0]; TMP = tempfile.mkdtemp(prefix=f'pero{PORT}_', dir=os.environ['PRINTAIC_ROOT'] + '/bne')


class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def _send(self, code, obj):
        b = json.dumps(obj, ensure_ascii=False).encode(); self.send_response(code); self.send_header('Content-Type', 'application/json'); self.send_header('Content-Length', str(len(b))); self.end_headers(); self.wfile.write(b)

    def do_GET(self):
        self._send(200, dict(ok=True, pages=N[0], port=PORT)) if self.path == '/health' else self._send(404, {})

    def do_POST(self):
        if self.path != '/page': return self._send(404, {})
        try:
            data = self.rfile.read(int(self.headers['Content-Length'])); pid = self.headers.get('X-Page-Id', 'page')
            im, fmt, trunc = open_rgb(data, pid); W, H = im.size
            with LOCK:
                reset()
                pl = pp.process_page(np.ascontiguousarray(np.asarray(im)[:, :, ::-1]), PageLayout(id=pid, page_size=(H, W)))
                ap = f'{TMP}/{pid}.alto.xml'; pl.to_altoxml(ap); add_polygons(ap, pl, W, H); alto = open(ap, encoding='utf-8').read(); os.remove(ap)
                N[0] += 1
            raw = {l.id: l.transcription for r in pl.regions for l in r.lines if l.transcription and l.transcription.strip()}
            ids = [l.id for r in pl.regions for l in r.lines if l.transcription and l.transcription.strip()]
            self._send(200, dict(alto=alto, W=W, H=H, format=fmt, raw=raw, ids=ids, truncated=trunc))
            del pl, im, data; gc.collect(); _LIBC.malloc_trim(0)
            if _rss() > RSS_MAX and LOCK.acquire(timeout=600):   # recycle between requests (holding the lock: no page is mid-way)
                print(time.strftime('%Y-%m-%d %H:%M:%S'), 'PERO_RSS_RECYCLE', PORT, round(_rss() / 1024 ** 3, 1), 'GB after', N[0], 'pages', file=sys.stderr, flush=True)
                self.wfile.flush(); os.execv(sys.executable, sys.orig_argv)
        except Exception as e:   # 20 Nov (Vicent): every 500 is logged with its exception (stderr -> svc_*.log)
            print(time.strftime('%Y-%m-%d %H:%M:%S'), 'PERO_500', PORT, self.headers.get('X-Page-Id', '?'), repr(e)[:500], file=sys.stderr, flush=True)
            self._send(500, dict(error=repr(e)[:500]))


print('PERO_SERVICE_READY', PORT, flush=True)
ThreadingHTTPServer(('127.0.0.1', PORT), H).serve_forever()
