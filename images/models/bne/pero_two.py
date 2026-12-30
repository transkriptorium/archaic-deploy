"""PERO in two calls: `/lines` (the page's lines, no text) and `/read` (the text of given lines), beside `/page/v2`, which does both and is untouched.

The pure parts live here so that they can be tested without a model: the page document of the lines, the layout PERO reads from a page document that another
finder may have made, the heights of such a line, the lines that cannot be cut (named, never silently empty), the multipart body of `/read`.
pero_ocr is imported lazily where a function needs its layout classes. Coordinates of a page document are whole pixels; PERO's own are floats.
"""
import email.parser
import email.policy
import json
import math
from datetime import datetime, timezone

import numpy as np

MAX_LINES = 5000
# Why a line was not read (the `why` of an entry of `unread`).
NO_BASELINE, NO_CONTOUR, NO_HEIGHT, OUTSIDE, CROP_FAILED = 'no_baseline', 'no_contour', 'no_height', 'outside_page', 'crop_failed'


class BadRequest(ValueError):
    """A request the service refuses with a 400 (the message is the answer's `error`)."""


def parse_multipart(content_type, body):
    """{part name: bytes} of a multipart/form-data body."""
    if not (content_type or '').lower().startswith('multipart/form-data'):
        raise BadRequest('`/read` takes multipart/form-data with the parts `image` and `tsdo`')
    msg = email.parser.BytesParser(policy=email.policy.HTTP).parsebytes(b'Content-Type: ' + content_type.encode() + b'\r\n\r\n' + body)
    if not msg.is_multipart():
        raise BadRequest('the multipart body has no parts')
    out = {}
    for part in msg.iter_parts():
        name = part.get_param('name', header='content-disposition')
        if name:
            out[name] = part.get_payload(decode=True) or b''
    return out


def _xy(points, W, H):
    return [dict(x=int(min(max(round(float(p[0])), 0), W)), y=int(min(max(round(float(p[1])), 0), H))) for p in np.asarray(points, float).reshape(-1, 2)]


def page_to_tsdo(pl, pid, W, H, operation):
    """The page document of what the layout parsers found: regions with their contours, lines with baseline and contour, no text. Ids are PERO's."""
    regions = {}
    for r in pl.regions:
        lines = {l.id: dict(id=l.id, baseline=_xy(l.baseline, W, H), contour=dict(exterior=_xy(l.polygon, W, H))) for l in r.lines}
        regions[r.id] = dict(id=r.id, contour=dict(exterior=_xy(r.polygon, W, H)), order=dict(inner_order=[l.id for l in r.lines]), text_lines=lines)
    now = datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')
    return dict(image=dict(name=pid, width=int(W), height=int(H)), metadata=dict(history=dict(operations=[dict(date=now, operation=operation)])),
                order=dict(inner_order=[r.id for r in pl.regions]), text_regions=regions, text_annotations={})


def _points(v):
    """[{x, y}, ...] -> float array (n, 2); anything else is an empty one."""
    try:
        return np.array([[float(p['x']), float(p['y'])] for p in v], float).reshape(-1, 2)
    except (TypeError, KeyError, ValueError):
        return np.zeros((0, 2))


def heights_from_contour(baseline, polygon, n=10):
    """(up, down): the mean distance from the baseline to the contour along the baseline's normal, at n points spread along the baseline (the same points every
    time: PERO's own `guess_line_heights_from_polygon`, which it uses for lines imported from PAGE XML, draws them at random). A line whose contour the normal
    never crosses gets 0.8 and 0.2 of the contour's height, as PERO does."""
    from pero_ocr.core.layout import TextLine, guess_height_at_point, guess_height_simple
    line = TextLine(baseline=baseline, polygon=polygon)
    ups, downs = [], []
    try:
        for t in np.linspace(0, 1, n):
            at = _along(baseline, t)
            h = guess_height_at_point(line, at)
            if h is not None:
                ups.append(h[0]); downs.append(h[1])
    except Exception:
        ups = []
    if ups:
        return float(np.mean(ups)), float(np.mean(downs))
    up, down = guess_height_simple(line)
    return float(up), float(down)


def _along(baseline, t):
    """The point at fraction t of the baseline's length."""
    b = np.asarray(baseline, float)
    seg = np.hypot(*np.diff(b, axis=0).T)
    d = np.concatenate([[0], np.cumsum(seg)])
    if d[-1] == 0:
        return b[0]
    x = t * d[-1]
    i = min(int(np.searchsorted(d, x, side='right')) - 1, len(b) - 2)
    f = (x - d[i]) / max(seg[i], 1e-9)
    return b[i] * (1 - f) + b[i + 1] * f


def layout_from_tsdo(doc, W, H, pid, heights='contour', scale=1.0, image_heights=None):
    """(PageLayout, lines, unread) from a page document. `lines`: [(region id, line id, TextLine)] of the lines that can be cut, in the page's reading order; `unread`:
    [dict(region, line, why)] of those that cannot. heights: 'contour' (guessed from each contour) or 'image' (`image_heights(baseline) -> (up, down)`, the page's
    own height map at the baseline); `scale` multiplies them (a trial knob)."""
    from pero_ocr.core.layout import PageLayout, RegionLayout, TextLine
    if not isinstance(doc, dict) or not isinstance(doc.get('text_regions'), dict):
        raise BadRequest('`tsdo` is not a page document with `text_regions`')
    pl = PageLayout(id=pid, page_size=(H, W)); lines, unread, seen = [], [], set()
    order = [r for r in (doc.get('order') or {}).get('inner_order', []) if r in doc['text_regions']]
    order += [r for r in doc['text_regions'] if r not in order]
    for rid in order:
        r = doc['text_regions'][rid]
        region = RegionLayout(rid, _points((r.get('contour') or {}).get('exterior')))
        pl.regions.append(region)
        tl = r.get('text_lines') or {}
        lorder = [l for l in (r.get('order') or {}).get('inner_order', []) if l in tl] + [l for l in tl if l not in (r.get('order') or {}).get('inner_order', [])]
        for lid in lorder:
            if lid in seen:
                raise BadRequest(f'the line id `{lid}` is on the page twice: a line is named by its id alone')
            seen.add(lid); l = tl[lid]
            baseline, polygon = _points(l.get('baseline')), _points((l.get('contour') or {}).get('exterior'))
            why = None
            if len(baseline) < 2 or not np.isfinite(baseline).all():
                why = NO_BASELINE
            elif heights == 'contour' and len(polygon) < 3:
                why = NO_CONTOUR
            elif baseline[:, 0].max() < 0 or baseline[:, 1].max() < 0 or baseline[:, 0].min() >= W or baseline[:, 1].min() >= H:
                why = OUTSIDE
            if why is None:
                up, down = image_heights(baseline) if heights == 'image' else heights_from_contour(baseline, polygon)
                up, down = up * scale, down * scale
                if not (math.isfinite(up) and math.isfinite(down)) or up + down < 1:
                    why = NO_HEIGHT
            if why:
                unread.append(dict(region=rid, line=lid, why=why)); continue
            line = TextLine(id=lid, baseline=baseline, polygon=polygon if len(polygon) >= 3 else baseline, heights=np.array([up, down], np.float32))
            region.lines.append(line); lines.append((rid, lid, line))
    return pl, lines, unread


def uncuttable(pl, crop_engine, unread):
    """Takes out of the layout the lines that the cropper cannot cut (it would give them a blank picture and a silent empty text) and names them."""
    for region in pl.regions:
        keep = []
        for l in region.lines:
            try:
                coords = crop_engine.get_crop_inputs(l.baseline, l.heights, crop_engine.line_height)
                ok = coords.size > 0 and np.isfinite(coords).all()
            except Exception:
                ok = False
            if ok:
                keep.append(l)
            else:
                unread.append(dict(region=region.id, line=l.id, why=CROP_FAILED))
        region.lines = keep
    return unread


def merge_reading(doc, body, lines, unread=()):
    """The input page with `text` and `score` put on each line that was read; the words of each as {line id: [{text, box: [x, y, w, h], wc}]}. Everything else
    of the page, and every id, is as it came. `body` is the compact reply (`pero_compact.compact_page`) of the layout that was read."""
    got = {l['id']: l for r in body['regions'] for l in r['lines']}
    words = {}
    for u in unread:   # not read: no text, whatever it came with
        line = doc['text_regions'][u['region']]['text_lines'][u['line']]
        line['text'] = ''; line.pop('score', None)
    for rid, lid, _ in lines:
        d, line = got.get(lid), doc['text_regions'][rid]['text_lines'][lid]
        text = (d or {}).get('text', '')
        line['text'] = text
        if text.strip() and 'conf' in d:
            line['score'] = d['conf']
        words[lid] = [dict(text=w['text'], box=[w['x'], w['y'], w['w'], w['h']], **({'wc': w['wc']} if 'wc' in w else {})) for w in (d or {}).get('words', [])]
    return words


def answer(doc, words, unread, engine):
    """The reply of `/read`: the page as `tsdo`, the words of its lines, the lines that were not read (named, with why), the engine."""
    return dict(tsdo=doc, words=words, unread=unread, lines=sum(len(r.get('text_lines') or {}) for r in doc['text_regions'].values()), engine=engine)


def dumps(obj):
    return json.dumps(obj, ensure_ascii=False, separators=(',', ':'))


def run_read(pp, img, pl, pid, W, H, fmt, trunc, model, want=False, k=3):
    """The reading of a layout whose lines are given: cropper, OCR, decoder, confidences, the steps of `PageParser.process_page` after the layout parsers.
    Returns (compact body, blob or None) as `pero_compact.run_v2` does. The caller holds the lock and has reset the parser."""
    from pero_compact import DenseTap, compact_page, engine_info
    cropper = pp.line_cropper; unavailable = None; dense = None

    def read(layout):
        if not any(r.lines for r in layout.regions):
            return layout   # nothing to read: PERO's OCR step is not asked about an empty page
        layout = cropper.process_page(img, layout)
        layout = pp.ocr.process_page(img, layout)
        if pp.decoder:
            layout = pp.decoder.process_page(layout)
        pp.update_confidences(layout)
        return layout
    if want and not pp.ocr.provides_ctc_logits: unavailable = 'model_type transformer'
    elif want and cropper is None: unavailable = 'no line cropper'
    if want and unavailable is None:
        with DenseTap(pp.ocr.ocr_engine) as tap: pl = read(pl)
        ls = list(pl.lines_iterator())
        if len(ls) == len(tap.slices): dense = dict(zip((l.id for l in ls), tap.slices))
        else: unavailable = 'line/slice count mismatch'
    else:
        pl = read(pl)
    blob = bytearray()
    body = compact_page(pl, pid, W, H, fmt, trunc, engine_info(model), detail='words', dense=dense, crop_engine=cropper.crop_engine if cropper else None,
                        k=k, alphabet=pp.ocr.ocr_engine.characters if dense is not None else None, unavailable=unavailable, blob=blob)
    return body, (blob if dense is not None else None)


def engine_name(model):
    """The engine's name as the answers give it."""
    return dict(creator='Project PERO', name='PERO OCR', model=model)
