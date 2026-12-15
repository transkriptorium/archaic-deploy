"""The PERO v2 reply (docs/PERO_V2.md), built straight from the PageLayout: no ALTO, no temp file.
Coordinates match `to_altoxml` + `alto_poly.add_polygons`: the same word-boundary code (align_text, get_line_confidence, the cropper),
the same integer truncation, the same clamp rule. pero_ocr is imported lazily so the pure parts run without torch."""
import json
import struct
from datetime import datetime, timezone

import numpy as np


def clamp_boxes(b, W, H):
    """alto_poly._clamp_box, vectorised: rows of (x, y, w, h) -> clamped rows. x1 is taken from the unclamped x."""
    b = np.asarray(b, np.int64).reshape(-1, 4)
    x, y = np.clip(b[:, 0], 0, W - 1), np.clip(b[:, 1], 0, H - 1)
    x1, y1 = np.minimum(np.maximum(b[:, 0] + b[:, 2], x), W), np.minimum(np.maximum(b[:, 1] + b[:, 3], y), H)
    return np.stack([x, y, x1 - x, y1 - y], 1)


def _rect(c):
    return dict(x=int(c[0]), y=int(c[1]), w=int(c[2]), h=int(c[3]))


def _pts(p, W, H):
    p = np.asarray(p, float).reshape(-1, 2)
    return np.stack([np.clip(p[:, 0], 0, W - 1), np.clip(p[:, 1], 0, H - 1)], 1).round().astype(int).tolist()


def _hwvh(poly):
    xy = list(zip(*poly))
    return max(xy[1]) - min(xy[1]), max(xy[0]) - min(xy[0]), min(xy[1]), min(xy[0])


def log_softmax(x):
    x = x.astype(np.float64); m = x.max(1, keepdims=True)
    return x - m - np.log(np.exp(x - m).sum(1, keepdims=True))


def frame_xy(coords, heights, T, W, H):
    """Page pixel of the centre of frame t on the baseline. coords: the cropper's map (rows, cols, 2) crop pixel -> page (x, y);
    the baseline is the row where the vertical coordinate linspace(-h0, h1) is 0; frame t (tight slice) centres on crop column 4t+2."""
    rows, cols = coords.shape[:2]
    r = heights[0] / (heights[0] + heights[1]) * (rows - 1); r0 = min(int(r), rows - 2) if rows > 1 else 0; f = r - r0
    base = coords[r0] * (1 - f) + coords[min(r0 + 1, rows - 1)] * f
    c = np.clip(4 * np.arange(T) + 2, 0, cols - 1)
    return (np.clip(base[c, 0], 0, W - 1).round().astype(int).tolist(), np.clip(base[c, 1], 0, H - 1).round().astype(int).tolist())


def top_k(lp, k):
    """Per frame the k best classes (best first), the blank (last index) always kept; u16 LE index bytes and u8 quantised -ln p * 16 bytes."""
    k = min(k, lp.shape[1]); idx = np.argsort(-lp, axis=1, kind='stable')[:, :k]
    idx[~(idx == lp.shape[1] - 1).any(1), -1] = lp.shape[1] - 1
    q = np.rint(np.clip(-np.take_along_axis(lp, idx, 1) * 16, 0, 255)).astype(np.uint8)
    return idx.astype('<u2').tobytes(), q.tobytes(), k


class DenseTap:
    """Context manager on the OCR engine: the same process_lines the page parser calls, but the dense logits are kept (tight slice) before the
    usual sparse conversion (lines 168-171 of line_ocr_engine.py), so the ALTO-equivalent output of the page is unchanged."""
    def __init__(self, engine):
        self.engine, self.slices = engine, []

    def __enter__(self):
        from scipy import sparse
        from pero_ocr.ocr_engine.softmax import softmax
        orig = self.engine.process_lines

        def process_lines(lines, sparse_logits=True, tight_crop_logits=False, no_logits=False):
            tr, lg, co = orig(lines, sparse_logits=False)
            for i, l in enumerate(lg):
                self.slices.append(l[co[i][0]:co[i][1]].copy())
                if sparse_logits:
                    l[softmax(l, axis=1) < 0.0001] = 0; lg[i] = sparse.csc_matrix(l)
            return tr, lg, co
        self.engine.process_lines = process_lines
        return self

    def __exit__(self, *a):
        del self.engine.process_lines


def _words(line, W, H, text_box):
    """The word loop of PageLayout.to_altoxml_string, returning (words, char_conf, line_conf)."""
    from pero_ocr.core.arabic_helper import ArabicHelper
    from pero_ocr.core.confidence_estimation import get_line_confidence
    from pero_ocr.core.crop_engine import EngineLineCropper
    from pero_ocr.core.force_alignment import align_text
    t = line.transcription; parts = t.split(); lh, lw, lv, lx = text_box
    try:
        char_to_num = {c: i for i, c in enumerate(line.characters)}; blank_idx = line.logits.shape[1] - 1
        label = [0 if char_to_num.get(c, blank_idx) >= blank_idx else char_to_num[c] for c in t]
        logits = line.get_dense_logits()[line.logit_coords[0]:line.logit_coords[1]]
        logprobs = line.get_full_logprobs()[line.logit_coords[0]:line.logit_coords[1]]
        aligned = align_text(-logprobs, np.array(label), blank_idx)
    except (ValueError, IndexError, TypeError):   # to_altoxml's fallback: equal-width words, confidence 0 (it writes no WC; v2 needs one)
        avg = (lx + lw) / len(parts)
        return [dict(text=w, x=int(lx + i * avg), y=int(lv), w=int(avg), h=int(lh), wc=0) for i, w in enumerate(parts)], [], 0
    coords = EngineLineCropper(poly=2).get_crop_inputs(line.baseline, line.heights, 16)
    sp = [-1] + [p for p, c in enumerate(t) if c == ' '] + [len(aligned)]
    spans = [[aligned[sp[i] + 1], aligned[sp[i + 1] - 1]] for i in range(len(sp) - 1) if sp[i] != sp[i + 1] - 1]
    lm = coords.shape[1] / logits.shape[0]
    conf = get_line_confidence(line, np.array(label), aligned, logprobs); lconf = np.quantile(conf, .5)
    arabic = ArabicHelper(); is_ar = arabic.is_arabic_line(t); out = []; n = 0
    for w, (a, b) in enumerate(spans):
        ext = 2
        while coords.size > 0 and ext < 40:
            ax = coords[:, max(0, int((a - ext) * lm)):int((b + ext) * lm), 0]; ay = coords[:, max(0, int((a - ext) * lm)):int((b + ext) * lm), 1]
            if ax.size == 0 or ay.size == 0: ext += 1
            else: break
        if coords.size == 0 or ax.size == 0 or ay.size == 0:
            ax = line.baseline[:, 0]; ay = np.concatenate([line.baseline[:, 1] - line.heights[0], line.baseline[:, 1] + line.heights[1]])
        wc = 1 if lconf == 1 else (round(float(np.quantile(conf[n:n + len(parts[w])], .5)), 2) if conf.size else None)
        out.append(dict(text=arabic.label_form_to_string(parts[w]) if is_ar else parts[w], x=int(np.min(ax)), y=int(np.min(ay)),
                        w=int(np.max(ax) - np.min(ax)), h=int(np.max(ay) - np.min(ay)), wc=wc, end=int(np.max(ax)),
                        chars=np.round(conf[n:n + len(parts[w])], 3).tolist()))
        n += len(parts[w]) + 1
    return out, np.round(conf, 3).tolist(), float(lconf)


def compact_page(pl, pid, W, H, fmt, trunc, engine, detail='words', dense=None, crop_engine=None, k=3, alphabet=None, unavailable=None, blob=None):
    """pl: the PageLayout after process_page. dense: {line id: raw dense logits (tight slice)} when the matrix was asked for (needs crop_engine, alphabet, blob: a bytearray the matrices are appended to; logits carry off/len into it)."""
    ps_v, ps_h, ps_hh, ps_ww = H, W, 0, 0; regions = []
    for ri, r in enumerate(pl.regions):
        bh, bw, bv, bx = _hwvh(r.polygon)
        ps_hh = max(ps_v + ps_hh, bv + bh); ps_ww = max(ps_h + ps_ww, bx + bw); ps_v = min(ps_v, bv); ps_h = min(ps_h, bx)
        ps_hh -= ps_v; ps_ww -= ps_h
        lines = []
        for li, l in enumerate(r.lines):
            t = l.transcription or ''
            lh, lw, lv, lx = box = _hwvh(l.polygon)
            bb = clamp_boxes([[int(lx), int(lv), int(lw), int(lh)]], W, H)[0]
            by = min(max(int(np.average(np.array(l.baseline)[:, 1])), 0), H - 1)
            d = dict(id=l.id, order=li, baseline=[[int(bb[0]), by], [int(bb[0] + bb[2]), by]], polygon=_pts(l.polygon, W, H), bbox=_rect(bb), text=t)
            if t.strip():
                words, cc, d['conf'] = _words(l, W, H, box)
                if words:
                    wb = clamp_boxes([[w['x'], w['y'], w['w'], w['h']] for w in words], W, H)
                    for w, c in zip(words, wb):
                        e = w.pop('end', None); w.update(_rect(c))
                        if w['wc'] is None: del w['wc']
                        e = None if e is None else min(max(e, 0), W - 1)   # the SP HPOS as _clamp_box leaves it
                        if e is not None and e != c[0] + c[2]: w['x_end'] = e
                        if detail == 'lines': w.pop('chars', None)
                d['words'] = words
                if detail != 'lines': d['char_conf'] = cc
                if dense is not None and l.id in dense and crop_engine is not None:
                    m = _matrix(l, dense[l.id], crop_engine, k, W, H, blob)
                    if m: d['logits'] = m
            lines.append(d)
        rb = clamp_boxes([[int(bx), int(bv), int(bw), int(bh)]], W, H)[0]
        regions.append(dict(id=f'block_{r.id}', order=ri, polygon=_pts(r.polygon, W, H), bbox=_rect(rb), lines=lines))
    out = dict(version=2, page=dict(id=pid, w=W, h=H, format=fmt, truncated=bool(trunc)), engine=engine,
               print_space=_rect(clamp_boxes([[int(ps_h), int(ps_v), int(ps_ww), int(ps_hh)]], W, H)[0]), regions=regions)
    if unavailable: out['logits_unavailable'] = unavailable
    elif dense is not None: out['alphabet'] = list(alphabet)
    return out


def _matrix(line, raw, crop_engine, k, W, H, blob):
    try:
        coords = crop_engine.get_crop_inputs(line.baseline, line.heights, crop_engine.line_height)
    except Exception:
        return None
    T = raw.shape[0]
    if T < 1 or (32 + coords.shape[1]) // 4 - 8 != T: return None   # the crop the engine saw was not this one (failed crop)
    fx, fy = frame_xy(coords, [h * crop_engine.scale for h in line.heights], T, W, H)
    idx, lp, kk = top_k(log_softmax(raw), k)
    off = len(blob); blob += idx + lp
    return dict(frames=T, k=kk, fx=fx, fy=fy, off=off, len=len(idx) + len(lp))


def binary_body(body, blob):
    """The X-Logits reply: u32 LE json length, the JSON, the blob."""
    j = json.dumps(body, ensure_ascii=False, separators=(',', ':')).encode()
    return struct.pack('<I', len(j)) + j + bytes(blob)


def engine_info(model):
    """What create_ocr_processing_element writes to the ALTO OCRProcessing."""
    return dict(creator='Project PERO', name='PERO OCR', version='v0.1.0', model=model,
                processed_at=datetime.now(timezone.utc).replace(tzinfo=None).isoformat())


def run_v2(pp, img, pid, W, H, fmt, trunc, model, detail='words', want=False, k=3):
    """The /page/v2 work after the image is decoded (caller holds the lock and has reset the parser): (body, blob), blob None unless the matrix is sent."""
    from pero_ocr.core.layout import PageLayout
    new = lambda: PageLayout(id=pid, page_size=(H, W))
    cropper = pp.line_cropper; unavailable = None; dense = None
    if want and not pp.ocr.provides_ctc_logits: unavailable = 'model_type transformer'
    elif want and cropper is None: unavailable = 'no line cropper'
    if want and unavailable is None:
        with DenseTap(pp.ocr.ocr_engine) as tap: pl = pp.process_page(img, new())
        ls = list(pl.lines_iterator())
        if len(ls) == len(tap.slices): dense = dict(zip((l.id for l in ls), tap.slices))
        else: unavailable = 'line/slice count mismatch'
    else:
        pl = pp.process_page(img, new())
    blob = bytearray()
    body = compact_page(pl, pid, W, H, fmt, trunc, engine_info(model), detail=detail, dense=dense, crop_engine=cropper.crop_engine if cropper else None,
                        k=k, alphabet=pp.ocr.ocr_engine.characters if dense is not None else None, unavailable=unavailable, blob=blob)
    return body, (blob if dense is not None else None)
