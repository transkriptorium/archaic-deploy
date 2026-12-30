"""The trial of PERO in two calls against `/page/v2`, on a running service (it can be a CPU one: PERO_DEVICE=cpu) and a folder of public pages.

    python3 pero_two_trial.py --url http://127.0.0.1:8401 --pages DIR_OF_JPEGS [--n 10] [--foreign-lines http://127.0.0.1:8808/lines] [--out result.json]

For each page: `/page/v2` (the reading as it is today), then `/lines` and `/read` with those lines, then `/read` again with the heights guessed from the contour changed by a
factor (what a finder that draws tighter or looser contours would give), and with the heights taken from the image (`X-Heights: image`). The lines are paired by
id; a line's text is compared with its text from `/page/v2` (character errors over the characters of `/page/v2`'s text). With --foreign-lines (the handwriting service's `/lines`: image as the body, answer `{"tsdo": page, ...}`) the first --foreign-pages pages are read with the lines of that finder, with
the heights from its contours and with the heights from the page's own map (`X-Heights: image`), and compared with `/page/v2`'s reading of the page as a whole. Nothing of a page is printed: only counts."""
import argparse, glob, json, os, sys, time, urllib.request, urllib.error, uuid


def post(url, body, headers):
    req = urllib.request.Request(url, data=body, headers=headers, method='POST')
    try:
        r = urllib.request.urlopen(req, timeout=3600); return r.status, r.read(), r.headers.get('content-type', '')
    except urllib.error.HTTPError as e:
        return e.code, e.read(), ''


def multipart(parts):
    b = 'B' + uuid.uuid4().hex; out = b''
    for name, fname, data in parts:
        head = f'--{b}\r\nContent-Disposition: form-data; name="{name}"' + (f'; filename="{fname}"' if fname else '') + '\r\n\r\n'
        out += head.encode() + data + b'\r\n'
    return out + f'--{b}--\r\n'.encode(), f'multipart/form-data; boundary={b}'


def edit(a, b):
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        cur = [i]
        for j, cb in enumerate(b, 1):
            cur.append(min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (ca != cb)))
        prev = cur
    return prev[-1]


def v2_lines(body):
    return {l['id']: l.get('text', '') for r in json.loads(body)['regions'] for l in r['lines']}


def tsdo_texts(doc):
    return {lid: l.get('text', '') for r in doc['text_regions'].values() for lid, l in (r.get('text_lines') or {}).items()}


def differing(ref, got):
    """The lines whose text is not the same, by id, with the character edits and the length of the reference line (no text)."""
    return [[lid, edit(t, got.get(lid, '')), len(t)] for lid, t in ref.items() if got.get(lid, '') != t]


def compare(ref, got):
    """(characters of the reference, character errors, lines, equal lines, lines missing in got)"""
    n = e = eq = miss = 0
    for lid, t in ref.items():
        if lid not in got: miss += 1; n += len(t); e += len(t); continue
        n += len(t); d = edit(t, got[lid]); e += d; eq += d == 0
    return dict(chars=n, errors=e, cer=round(e / n, 5) if n else 0.0, lines=len(ref), equal_lines=eq, missing=miss)


def page_compare(ref, got):
    """Two readings of one page by different lines: the page text in the order of the lines (character errors of the whole text) and, whatever the order, the words
    (the share of the reference's words that the other reading has too, and the other way: a word is taken once for each time it is there)."""
    a, b = ' '.join(ref), ' '.join(got)
    from collections import Counter
    wa, wb = Counter(a.split()), Counter(b.split()); common = sum((wa & wb).values())
    return dict(chars=len(a), cer_in_order=round(edit(a, b) / max(len(a), 1), 4), words=sum(wa.values()), words_found=round(common / max(sum(wa.values()), 1), 4),
                words_surplus=round(1 - common / max(sum(wb.values()), 1), 4))


def main():
    ap = argparse.ArgumentParser(); ap.add_argument('--url', required=True); ap.add_argument('--pages', required=True); ap.add_argument('--n', type=int, default=10)
    ap.add_argument('--foreign-lines'); ap.add_argument('--foreign-dir', help='a folder of <page>.json, each the answer of the other finder\'s /lines for that page (for a service with no network)'); ap.add_argument('--variants', type=int, default=3, help='the scaled and `image` readings are made for the first N pages only'); ap.add_argument('--foreign-pages', type=int, default=3); ap.add_argument('--out'); a = ap.parse_args()
    pages = sorted(glob.glob(os.path.join(a.pages, '*.jpg')))[:a.n]; res = []
    for path in pages:
        pid = os.path.basename(path)[:-4]; img = open(path, 'rb').read(); h = {'X-Page-Id': pid}; row = dict(page=pid)
        t = time.time(); s, b, _ = post(a.url + '/page/v2', img, {**h, 'X-Detail': 'lines'}); row['v2_s'] = round(time.time() - t, 1)
        if s != 200: row['error'] = f'/page/v2 {s}'; res.append(row); continue
        ref = v2_lines(b)
        t = time.time(); s, b, _ = post(a.url + '/lines', img, h); row['lines_s'] = round(time.time() - t, 1)
        if s != 200: row['error'] = f'/lines {s}'; res.append(row); continue
        doc = json.loads(b)['tsdo']; row['lines_found'] = sum(len(r['text_lines']) for r in doc['text_regions'].values()); row['v2_lines'] = len(ref)
        body, ct = multipart([('image', pid + '.jpg', img), ('tsdo', None, json.dumps(doc).encode())])
        for name, extra in (('read', {}), *((('read_heights_image', {'X-Heights': 'image'}), *((f'read_scale_{f}', {'X-Heights-Scale': str(f)}) for f in (0.7, 0.85, 1.15, 1.3))) if len(res) < a.variants else ())):
            t = time.time(); s, b, _ = post(a.url + '/read', body, {**h, 'Content-Type': ct, **extra})
            if s != 200: row[name] = dict(error=s); continue
            r = json.loads(b); row[name] = dict(compare(ref, tsdo_texts(r['tsdo'])), unread=len(r['unread']), seconds=round(time.time() - t, 1), **({'differing': differing(ref, tsdo_texts(r['tsdo']))} if name == 'read' else {}))
        res.append(row); print(json.dumps(row), flush=True)
    if (a.foreign_lines or a.foreign_dir) and pages:
        # the case of another finder: the handwriting finder's lines (it answers {"tsdo": page, ...}), read with the heights guessed from its contours and with the heights of the page's own map
        for path in pages[:a.foreign_pages]:
            img = open(path, 'rb').read(); pid = os.path.basename(path)[:-4]
            if a.foreign_dir:
                f = os.path.join(a.foreign_dir, pid + '.json'); s, b = (200, open(f, 'rb').read()) if os.path.exists(f) else (404, b'')
            else:
                s, b, _ = post(a.foreign_lines, img, {'X-Page-Id': pid})
            if s != 200: res.append(dict(page=pid, foreign=dict(error=f'finder {s}'))); continue
            doc = json.loads(b)['tsdo']; body, ct = multipart([('image', pid + '.jpg', img), ('tsdo', None, json.dumps(doc).encode())])
            s2, b2, _ = post(a.url + '/page/v2', img, {'X-Page-Id': pid, 'X-Detail': 'lines'})
            ref = list(v2_lines(b2).values()); row = dict(page=pid, foreign=dict(finder_lines=sum(len(r.get('text_lines') or {}) for r in doc['text_regions'].values()), v2_lines=len(ref)))
            for name, extra in (('contour', {}), ('image', {'X-Heights': 'image'})):
                s3, b3, _ = post(a.url + '/read', body, {'X-Page-Id': pid, 'Content-Type': ct, **extra})
                if s3 != 200: row['foreign'][name] = dict(error=s3); continue
                r = json.loads(b3); got = list(tsdo_texts(r['tsdo']).values()); row['foreign'][name] = dict(unread=len(r['unread']), why=sorted({u['why'] for u in r['unread']}), **page_compare(ref, got))
            res.append(row); print(json.dumps(row), flush=True)
    if a.out: json.dump(res, open(a.out, 'w'))


if __name__ == '__main__':
    sys.exit(main())
