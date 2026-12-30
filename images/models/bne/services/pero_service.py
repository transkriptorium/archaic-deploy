# edited: private default paths replaced by env
"""Persistent PERO service (venv: pero). One process = one PERO model, loaded once. Usage: pero_service.py <port>
POST /page/v2  same input; header X-Detail: lines drops per-char data, X-Logits: true (k from X-Logits-K, default 3, max 8) adds the recognition matrix as a binary part (application/x-pero-v2: u32 LE json length, json, blob; docs/PERO_V2.md). Compact JSON otherwise, no ALTO, no temp file.
POST /lines  body = the page image: the page's lines (contour, baseline, no text) as a page document (pero_two.py). POST /read  multipart `image` + `tsdo` (a page document with lines, PERO's or another finder's): the same page with `text` and `score`, the words, and the lines that could not be cut, named. See docs/PERO_TWO.md.
POST /page  body = the page image bytes as stored in the parquet; header X-Page-Id. Per request, exactly as run_bne3.py: PIL -> RGB -> BGR array,
pero_state reset (ParseNet last_downsample + random/np seeding), PageParser.process_page, to_altoxml, add_polygons.
Returns JSON {alto: str (PERO ALTO with polygons), W, H, format, raw: {line_id: transcription}, ids: [line ids in PERO order with text]}.
GET /health -> {"ok": true, "pages": n, "port": p, "api": [1, 2], "trim_every": n} (+ "readers": [ids] when PERO_READERS is set).
Model: PERO_MODEL_DIR picks the base model's directory (config.ini, ocr_engine.json and checkpoints, as PERO's released models;
default $PRINTAIC_ROOT/models/pero/pero_eu_cz_print_newspapers_2022-09-26). Its directory name is the base reader's id.
Readers: PERO_READERS="id=path[,id=path...]" loads extra line-reader checkpoints (PERO's TorchScript format, same charset as the
base model) once at start; a request picks one with the header X-Reader: <id> (both /page and /page/v2; X-Logits unchanged). No header, "base"
or the base model's directory name = the base reader; an unknown id is a 400. The reader is swapped under LOCK, so requests never mix (requests
for different readers serialise, as all requests do). A bad PERO_READERS stops the service at start with a one-line message (pero_readers.py). Requests are served one at a time per process (the model is not thread-safe)."""
import sys, os, io, json, threading, tempfile, configparser, time, gc, ctypes
# 24 Nov (RAM incident: 8403 grew to 204 GB RSS): one HTTP thread per request + glibc per-thread malloc arenas fragment the heap with page-size
# buffers. Few arenas (re-exec once with MALLOC_ARENA_MAX=2), gc + malloc_trim every PERO_TRIM_EVERY pages (default 8; 1 = after every page; always above the RSS guard), and an RSS guard: above PERO_RSS_MAX_GB the
# service re-execs itself (same PID, model reloaded) right after answering, between requests; clients retry while it reloads.
if os.environ.get('MALLOC_ARENA_MAX') is None:
    os.environ['MALLOC_ARENA_MAX'] = '2'; os.execv(sys.executable, sys.orig_argv)
TRIM_EVERY = max(1, int(os.environ.get('PERO_TRIM_EVERY', '8')))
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
from pero_compact import run_v2, binary_body
Image.MAX_IMAGE_PIXELS = None
import pero_readers, pero_two
PORT = int(sys.argv[1]); MD = pero_readers.model_dir(os.environ)
cfg = configparser.ConfigParser(); cfg.read(f'{MD}/config.ini'); pp = PageParser(cfg, config_path=MD, device=torch.device(os.environ.get('PERO_DEVICE', 'cuda:0'))); reset = make_reset(pp)
# Measured: 30720 (8x pero's 3840) reads 3.1x faster at the same CER/WER on 500 GT pages, peak 1.2 GB.
pp.ocr.ocr_engine.max_input_horizontal_pixels = int(os.environ.get('PERO_OCR_MAX_PX', '30720'))
BASE_ID = os.path.basename(MD); READERS = {pero_readers.BASE: pp.ocr.ocr_engine.model}; READERS_SET = bool(os.environ.get('PERO_READERS', '').strip())
try:
    _specs = pero_readers.parse(os.environ.get('PERO_READERS', ''), BASE_ID)
except pero_readers.ReaderSpecError as e:
    sys.exit(str(e))
_n_base = dict(pp.ocr.ocr_engine.model.named_parameters())['output_layer.weight'].shape[0]
for _rid, _path in _specs.items():
    _m = torch.jit.load(_path, map_location=pp.ocr.ocr_engine.device).eval(); _n = dict(_m.named_parameters())['output_layer.weight'].shape[0]
    if _n != _n_base: sys.exit(f'PERO_READERS: {_rid}: {_n} output classes, the base has {_n_base} (a reader must share the base charset)')
    READERS[_rid] = _m
EXTRA = sorted(k for k in READERS if k != pero_readers.BASE)
LOCK = threading.Lock(); N = [0]; _TMP = []


def _tmpdir():   # only /page writes a file; /page/v2 runs on a read-only filesystem
    if not _TMP: _TMP.append(tempfile.mkdtemp(prefix=f'pero{PORT}_', dir=os.environ['PRINTAIC_ROOT'] + '/bne'))
    return _TMP[0]


class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def _send(self, code, obj, raw=None, **kw):
        b = raw if raw is not None else json.dumps(obj, ensure_ascii=False, **kw).encode(); self.send_response(code); self.send_header('Content-Type', 'application/x-pero-v2' if raw is not None else 'application/json'); self.send_header('Content-Length', str(len(b))); self.end_headers(); self.wfile.write(b)

    def do_GET(self):
        self._send(200, dict(ok=True, pages=N[0], port=PORT, api=[1, 2], trim_every=TRIM_EVERY, **pero_readers.health_fields(EXTRA, BASE_ID, READERS_SET))) if self.path == '/health' else self._send(404, {})

    def do_POST(self):
        if self.path == '/lines': return self._lines()
        if self.path == '/read': return self._read()
        if self.path not in ('/page', '/page/v2'): return self._send(404, {})
        v2 = self.path == '/page/v2'
        try: k = min(8, max(1, int(self.headers.get('X-Logits-K', '3')))) if v2 else 3
        except ValueError: return self._send(400, dict(error='X-Logits-K must be an integer from 1 to 8'))
        rid = pero_readers.resolve(self.headers.get('X-Reader'), EXTRA, BASE_ID)
        if rid is None: return self._send(400, pero_readers.unknown_error(self.headers.get('X-Reader') or '', EXTRA, BASE_ID))
        try:
            data = self.rfile.read(int(self.headers['Content-Length'])); pid = self.headers.get('X-Page-Id', 'page')
            im, fmt, trunc = open_rgb(data, pid); W, H = im.size
            with LOCK:
              pp.ocr.ocr_engine.model = READERS[rid]
              try:
                reset(); img = np.ascontiguousarray(np.asarray(im)[:, :, ::-1])
                if v2:
                    body, blob = run_v2(pp, img, pid, W, H, fmt, trunc, (BASE_ID if rid == pero_readers.BASE else rid), 'lines' if self.headers.get('X-Detail') == 'lines' else 'words',
                                        self.headers.get('X-Logits', '').lower() == 'true', k)
                else:
                    pl = pp.process_page(img, PageLayout(id=pid, page_size=(H, W)))
                    ap = f'{_tmpdir()}/{pid}.alto.xml'; pl.to_altoxml(ap); add_polygons(ap, pl, W, H); alto = open(ap, encoding='utf-8').read(); os.remove(ap)
                N[0] += 1
              finally:
                pp.ocr.ocr_engine.model = READERS[pero_readers.BASE]
            if v2 and blob is not None: self._send(200, None, raw=binary_body(body, blob))
            elif v2: self._send(200, body, separators=(',', ':'))
            else:
                raw = {l.id: l.transcription for r in pl.regions for l in r.lines if l.transcription and l.transcription.strip()}
                ids = [l.id for r in pl.regions for l in r.lines if l.transcription and l.transcription.strip()]
                self._send(200, dict(alto=alto, W=W, H=H, format=fmt, raw=raw, ids=ids, truncated=trunc))
            del im, data
            if N[0] % TRIM_EVERY == 0 or _rss() > RSS_MAX: gc.collect(); _LIBC.malloc_trim(0)
            if _rss() > RSS_MAX and LOCK.acquire(timeout=600):   # recycle between requests (holding the lock: no page is mid-way)
                print(time.strftime('%Y-%m-%d %H:%M:%S'), 'PERO_RSS_RECYCLE', PORT, round(_rss() / 1024 ** 3, 1), 'GB after', N[0], 'pages', file=sys.stderr, flush=True)
                self.wfile.flush(); os.execv(sys.executable, sys.orig_argv)
        except Exception as e:   # every 500 is logged with its exception (stderr -> svc_*.log)
            print(time.strftime('%Y-%m-%d %H:%M:%S'), 'PERO_500', PORT, self.headers.get('X-Page-Id', '?'), repr(e)[:500], file=sys.stderr, flush=True)
            self._send(500, dict(error=repr(e)[:500]))


def _lines(self):
    """POST /lines: the layout parsers alone."""
    try:
        data = self.rfile.read(int(self.headers['Content-Length'])); pid = self.headers.get('X-Page-Id', 'page')
        im, fmt, trunc = open_rgb(data, pid); W, H = im.size
        with LOCK:
            reset(); img = np.ascontiguousarray(np.asarray(im)[:, :, ::-1]); pl = PageLayout(id=pid, page_size=(H, W))
            for lp in pp.layout_parsers: pl = lp.process_page(img, pl)
            N[0] += 1
        doc = pero_two.page_to_tsdo(pl, pid, W, H, f'PERO{{layout:{BASE_ID}}}')
        self._send(200, dict(tsdo=doc, lines=sum(len(r['text_lines']) for r in doc['text_regions'].values()), engine=pero_two.engine_name(BASE_ID)), separators=(',', ':'))
        del im, data
        if N[0] % TRIM_EVERY == 0 or _rss() > RSS_MAX: gc.collect(); _LIBC.malloc_trim(0)
    except Exception as e:
        print(time.strftime('%Y-%m-%d %H:%M:%S'), 'PERO_500', PORT, self.headers.get('X-Page-Id', '?'), repr(e)[:500], file=sys.stderr, flush=True)
        self._send(500, dict(error=repr(e)[:500]))


def _read(self):
    """POST /read: the lines given are cut and read; no layout parser runs. Headers: X-Reader, X-Logits, X-Logits-K as for /page/v2; X-Heights: contour (default) or image;
    X-Heights-Scale: a factor on the heights (a trial knob)."""
    try:
        pid = self.headers.get('X-Page-Id', 'page')
        try:
            parts = pero_two.parse_multipart(self.headers.get('Content-Type'), self.rfile.read(int(self.headers['Content-Length'])))
            if 'image' not in parts or 'tsdo' not in parts: raise pero_two.BadRequest('the parts `image` and `tsdo` are both needed')
            try: doc = json.loads(parts['tsdo'])
            except ValueError as e: raise pero_two.BadRequest(f'`tsdo` is not JSON: {e}')
            try: params = json.loads(parts['params']) if 'params' in parts else {}
            except ValueError as e: raise pero_two.BadRequest(f'`params` is not JSON: {e}')
            if not isinstance(params, dict): raise pero_two.BadRequest('`params` is a JSON object')
            # the settings: a header when it is sent, else the `params` part (reader, heights, heights_scale, logits, logits_k), else the default
            ask = lambda header, name, default: self.headers.get(header) if self.headers.get(header) is not None else params.get(name, default)
            try: k = min(8, max(1, int(ask('X-Logits-K', 'logits_k', 3))))
            except (TypeError, ValueError): raise pero_two.BadRequest('X-Logits-K (logits_k) must be an integer from 1 to 8')
            rid = pero_readers.resolve(ask('X-Reader', 'reader', None), EXTRA, BASE_ID)
            if rid is None: return self._send(400, pero_readers.unknown_error(str(ask('X-Reader', 'reader', '')), EXTRA, BASE_ID))
            mode = ask('X-Heights', 'heights', 'contour')
            try: scale = float(ask('X-Heights-Scale', 'heights_scale', 1))
            except (TypeError, ValueError): scale = 0
            if mode not in ('contour', 'image') or not scale > 0: raise pero_two.BadRequest('X-Heights (heights) is contour or image; X-Heights-Scale (heights_scale) a positive number')
            want = str(ask('X-Logits', 'logits', 'false')).lower() == 'true'
            im, fmt, trunc = open_rgb(parts['image'], pid); W, H = im.size
            n = sum(len(r.get('text_lines') or {}) for r in doc['text_regions'].values()) if isinstance(doc, dict) and isinstance(doc.get('text_regions'), dict) else 0
            if n > pero_two.MAX_LINES: raise pero_two.BadRequest(f'this page has {n} lines; at most {pero_two.MAX_LINES} are read')
        except pero_two.BadRequest as e: return self._send(400, dict(error=str(e)))
        with LOCK:
            pp.ocr.ocr_engine.model = READERS[rid]
            try:
                reset(); img = np.ascontiguousarray(np.asarray(im)[:, :, ::-1]); heights = None
                if mode == 'image':
                    from pero_ocr.layout_engines import layout_helpers
                    le = next(lp for lp in pp.layout_parsers if hasattr(getattr(lp, 'engine', None), 'get_heights')); maps, ds = le.engine.parsenet.get_maps_with_optimal_resolution(img)
                    heights = lambda b: tuple(le.engine.get_heights(maps, ds, layout_helpers.resample_baselines([b], num_points=40)[0]))
                try: pl, lines, unread = pero_two.layout_from_tsdo(doc, W, H, pid, mode, scale, heights)
                except pero_two.BadRequest as e: return self._send(400, dict(error=str(e)))
                pero_two.uncuttable(pl, pp.line_cropper.crop_engine, unread)
                kept = {id(l) for r in pl.regions for l in r.lines}; lines = [x for x in lines if id(x[2]) in kept]
                body, blob = pero_two.run_read(pp, img, pl, pid, W, H, fmt, trunc, (BASE_ID if rid == pero_readers.BASE else rid), want, k)
                N[0] += 1
            finally:
                pp.ocr.ocr_engine.model = READERS[pero_readers.BASE]
        words = pero_two.merge_reading(doc, body, lines, unread)
        out = pero_two.answer(doc, words, unread, body['engine'])
        if blob is not None: self._send(200, None, raw=pero_compact_binary({**body, 'tsdo': out['tsdo'], 'words': words, 'unread': unread, 'lines': out['lines']}, blob))
        else: self._send(200, out, separators=(',', ':'))
        del im, parts
        if N[0] % TRIM_EVERY == 0 or _rss() > RSS_MAX: gc.collect(); _LIBC.malloc_trim(0)
    except Exception as e:
        print(time.strftime('%Y-%m-%d %H:%M:%S'), 'PERO_500', PORT, self.headers.get('X-Page-Id', '?'), repr(e)[:500], file=sys.stderr, flush=True)
        self._send(500, dict(error=repr(e)[:500]))


H._lines, H._read = _lines, _read
pero_compact_binary = binary_body
print('PERO_SERVICE_READY', PORT, flush=True)
ThreadingHTTPServer(('127.0.0.1', PORT), H).serve_forever()
