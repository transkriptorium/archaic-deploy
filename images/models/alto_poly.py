# source: archAIc printed-docs pipeline, runners/alto_poly.py, copied verbatim
"""Add PERO's real line polygons to an ALTO file written by pero-ocr's PageLayout.to_altoxml.
pero writes one <TextLine> per line with non-empty transcription, in region/line order, without IDs or <Shape>.
We walk the same order, insert <Shape><Polygon POINTS="x,y x,y ..."/></Shape> as the first child of each TextLine,
and clamp every HPOS/VPOS (and WIDTH/HEIGHT) to the image so no negative / wrapped values remain."""
import numpy as np
from lxml import etree as ET


def _clamp_box(el, W, H):
    try:
        x = int(float(el.get('HPOS'))); y = int(float(el.get('VPOS')))
        w = int(float(el.get('WIDTH', 0))); h = int(float(el.get('HEIGHT', 0)))
    except (TypeError, ValueError):
        return
    x1, y1 = x + w, y + h
    x, y = min(max(x, 0), W - 1), min(max(y, 0), H - 1)
    x1, y1 = min(max(x1, x), W), min(max(y1, y), H)
    el.set('HPOS', str(x)); el.set('VPOS', str(y)); el.set('WIDTH', str(x1 - x)); el.set('HEIGHT', str(y1 - y))


def add_polygons(alto_path, page_layout, W, H):
    tree = ET.parse(alto_path); root = tree.getroot()
    ns = root.tag[1:].split('}')[0] if root.tag.startswith('{') else ''
    q = (lambda t: f'{{{ns}}}{t}') if ns else (lambda t: t)
    lines = [l for r in page_layout.regions for l in r.lines if l.transcription and l.transcription.strip()]
    tls = list(root.iter(q('TextLine')))
    if len(tls) != len(lines):
        raise ValueError(f'TextLine count {len(tls)} != PERO lines {len(lines)}')
    for tl, l in zip(tls, lines):
        p = np.asarray(l.polygon, float).reshape(-1, 2)
        p[:, 0] = np.clip(p[:, 0], 0, W - 1); p[:, 1] = np.clip(p[:, 1], 0, H - 1)
        pts = ' '.join(f'{int(round(x))},{int(round(y))}' for x, y in p)
        shape = ET.Element(q('Shape')); poly = ET.SubElement(shape, q('Polygon')); poly.set('POINTS', pts)
        tl.insert(0, shape)
        b = tl.get('BASELINE')
        if b is not None and b.lstrip('-').isdigit(): tl.set('BASELINE', str(min(max(int(b), 0), H - 1)))
    for el in root.iter():
        if el.get('HPOS') is not None and el.get('VPOS') is not None: _clamp_box(el, W, H)
    tree.write(alto_path, encoding='utf-8', xml_declaration=True)
    return len(tls)


def check(alto_path, W, H):
    """every TextLine: HPOS/VPOS/WIDTH/HEIGHT, BASELINE, Polygon >=4 points inside image"""
    root = ET.parse(alto_path).getroot(); bad = 0; n = 0
    for tl in root.iter():
        if not tl.tag.endswith('TextLine'): continue
        n += 1
        ok = all(tl.get(k) is not None for k in ('HPOS', 'VPOS', 'WIDTH', 'HEIGHT', 'BASELINE'))
        polys = [e for e in tl.iter() if e.tag.endswith('Polygon')]
        if not polys: ok = False
        else:
            pts = [tuple(map(int, s.split(','))) for s in polys[0].get('POINTS').split()]
            ok &= len(pts) >= 4 and all(0 <= x < W and 0 <= y < H for x, y in pts)
        ok &= all(int(e.get(k)) >= 0 for e in tl.iter() for k in ('HPOS', 'VPOS') if e.get(k) is not None)
        bad += not ok
    return n, bad
