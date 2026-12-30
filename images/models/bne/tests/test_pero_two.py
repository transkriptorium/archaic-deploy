"""CPU tests for PERO in two calls: the page document of the lines, the layout read from a page document, the heights of a foreign line, the lines that cannot be cut,
the multipart body. Uses pero_ocr's own classes (no torch, no GPU): PYTHONPATH=<pero-ocr checkout> pytest images/models/bne/tests (skipped without pero_ocr)."""
import json, os, sys
import numpy as np, pytest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
pytest.importorskip('pero_ocr.core.layout')
from pero_ocr.core.crop_engine import EngineLineCropper
from pero_ocr.core.layout import PageLayout, RegionLayout, TextLine
from pero_ocr.layout_engines.layout_helpers import baseline_to_textline
import pero_two as p2

W, H = 1000, 600


def line(lid, y, up=18, down=6, x0=100, x1=800, tilt=0.0):
    b = np.array([[x0, y], [x1, y + tilt * (x1 - x0)]], np.float32)
    return TextLine(id=lid, baseline=b, heights=np.array([up, down], np.float32), polygon=baseline_to_textline(b, [up, down]))


def layout():
    pl = PageLayout(id='p', page_size=(H, W))
    for rid, ys in (('r000', (100, 160)), ('r001', (300,))):
        r = RegionLayout(rid, np.array([[50, ys[0] - 40], [900, ys[0] - 40], [900, ys[-1] + 30], [50, ys[-1] + 30]], np.float32))
        r.lines = [line(f'{rid}-l{i + 1:03d}', y) for i, y in enumerate(ys)]
        pl.regions.append(r)
    return pl


def test_the_page_document_has_lines_without_text_and_pero_ids():
    d = p2.page_to_tsdo(layout(), 'p', W, H, 'PERO{layout:x}')
    assert d['image'] == dict(name='p', width=W, height=H) and d['order']['inner_order'] == ['r000', 'r001']
    r = d['text_regions']['r000']
    assert r['order']['inner_order'] == ['r000-l001', 'r000-l002']
    l = r['text_lines']['r000-l001']
    assert 'text' not in l and l['baseline'][0] == dict(x=100, y=100) and len(l['contour']['exterior']) >= 4
    json.dumps(d)   # the wire form is plain JSON


def test_a_line_given_back_has_its_own_heights_to_a_pixel():
    d = p2.page_to_tsdo(layout(), 'p', W, H, 'x')
    pl, lines, unread = p2.layout_from_tsdo(d, W, H, 'p')
    assert unread == [] and [x[1] for x in lines] == ['r000-l001', 'r000-l002', 'r001-l001']
    for _, _, l in lines:
        assert abs(l.heights[0] - 18) <= 1.5 and abs(l.heights[1] - 6) <= 1.5, l.heights


def test_the_heights_do_not_depend_on_chance_nor_on_the_call():
    d = p2.page_to_tsdo(layout(), 'p', W, H, 'x')
    a = [l.heights.tolist() for _, _, l in p2.layout_from_tsdo(d, W, H, 'p')[1]]
    np.random.seed(5)
    b = [l.heights.tolist() for _, _, l in p2.layout_from_tsdo(d, W, H, 'p')[1]]
    assert a == b


def test_the_scale_is_a_factor_on_both_heights():
    d = p2.page_to_tsdo(layout(), 'p', W, H, 'x')
    one = p2.layout_from_tsdo(d, W, H, 'p')[1][0][2].heights
    two = p2.layout_from_tsdo(d, W, H, 'p', scale=2.0)[1][0][2].heights
    assert np.allclose(two, one * 2)


def test_a_tilted_line_gets_heights_across_its_own_normal():
    b = np.array([[100, 100], [800, 160]], np.float32)
    l = TextLine(id='t', baseline=b, polygon=baseline_to_textline(b, [20, 8]))
    up, down = p2.heights_from_contour(b, l.polygon)
    assert abs(up - 20) < 2.5 and abs(down - 8) < 2.5


def test_lines_that_cannot_be_read_are_named_with_why():
    d = p2.page_to_tsdo(layout(), 'p', W, H, 'x')
    t = d['text_regions']['r000']['text_lines']
    t['r000-l001']['baseline'] = t['r000-l001']['baseline'][:1]
    t['r000-l002']['contour'] = dict(exterior=[])
    t['out'] = dict(id='out', baseline=[dict(x=5000, y=10), dict(x=5100, y=10)], contour=dict(exterior=[dict(x=5000, y=0), dict(x=5100, y=0), dict(x=5100, y=20), dict(x=5000, y=20)]))
    t['flat'] = dict(id='flat', baseline=[dict(x=100, y=400), dict(x=300, y=400)], contour=dict(exterior=[dict(x=100, y=400), dict(x=300, y=400), dict(x=200, y=400)]))
    pl, lines, unread = p2.layout_from_tsdo(d, W, H, 'p')
    why = {u['line']: u['why'] for u in unread}
    assert why['r000-l001'] == p2.NO_BASELINE and why['r000-l002'] == p2.NO_CONTOUR and why['out'] == p2.OUTSIDE
    assert [x[1] for x in lines] == ['r001-l001'] + (['flat'] if 'flat' not in why else [])
    assert all(u['region'] == 'r000' for u in unread)


def test_the_cropper_that_fails_names_the_line_and_takes_it_out():
    pl = layout()
    crop = EngineLineCropper(line_height=40, poly=2, scale=1.0)
    bad = line('r001-l009', 400); bad.baseline = np.array([[300, 400], [300, 400]], np.float32)   # a zero-length baseline: no direction to cut along
    pl.regions[1].lines.append(bad)
    unread = p2.uncuttable(pl, crop, [])
    assert [u['line'] for u in unread] == ['r001-l009'] and unread[0]['why'] == p2.CROP_FAILED
    assert [l.id for l in pl.regions[1].lines] == ['r001-l001']


def test_a_line_id_on_the_page_twice_is_refused_by_name():
    d = p2.page_to_tsdo(layout(), 'p', W, H, 'x')
    d['text_regions']['r001']['text_lines']['r000-l001'] = d['text_regions']['r000']['text_lines']['r000-l001']
    with pytest.raises(p2.BadRequest, match='r000-l001'):
        p2.layout_from_tsdo(d, W, H, 'p')


def test_what_is_not_a_page_document_is_refused():
    with pytest.raises(p2.BadRequest):
        p2.layout_from_tsdo({'image': {}}, W, H, 'p')


def test_the_reading_is_put_on_the_page_with_everything_else_as_it_came_and_the_unread_have_no_text():
    d = p2.page_to_tsdo(layout(), 'p', W, H, 'x')
    d['metadata']['keep'] = 'me'
    d['text_regions']['r000']['text_lines']['r000-l002']['text'] = 'old'
    pl, lines, unread = p2.layout_from_tsdo(d, W, H, 'p')
    unread = [dict(region='r000', line='r000-l002', why=p2.CROP_FAILED)]
    lines = [x for x in lines if x[1] != 'r000-l002']
    body = dict(regions=[dict(lines=[dict(id='r000-l001', text='hola mundo', conf=0.9, words=[dict(text='hola', x=1, y=2, w=3, h=4, wc=0.8), dict(text='mundo', x=5, y=2, w=3, h=4)])]),
                         dict(lines=[dict(id='r001-l001', text='', words=[])])])
    words = p2.merge_reading(d, body, lines, unread)
    t = d['text_regions']['r000']['text_lines']
    assert t['r000-l001']['text'] == 'hola mundo' and t['r000-l001']['score'] == 0.9
    assert t['r000-l002']['text'] == '' and 'score' not in t['r000-l002']
    assert d['text_regions']['r001']['text_lines']['r001-l001']['text'] == '' and 'score' not in d['text_regions']['r001']['text_lines']['r001-l001']
    assert words['r000-l001'] == [dict(text='hola', box=[1, 2, 3, 4], wc=0.8), dict(text='mundo', box=[5, 2, 3, 4])] and d['metadata']['keep'] == 'me'


def test_the_multipart_body_is_split_by_part_name():
    b = b'--B\r\nContent-Disposition: form-data; name="image"; filename="a.jpg"\r\nContent-Type: image/jpeg\r\n\r\n\xff\xd8abc\r\n--B\r\nContent-Disposition: form-data; name="tsdo"\r\n\r\n{"a": 1}\r\n--B--\r\n'
    parts = p2.parse_multipart('multipart/form-data; boundary=B', b)
    assert parts['image'] == b'\xff\xd8abc' and json.loads(parts['tsdo']) == {'a': 1}
    with pytest.raises(p2.BadRequest):
        p2.parse_multipart('application/json', b'{}')


# ---- the reading step with a stand-in for PERO's OCR: ids, text, certainty, words and the matrix of lines that came from a page document ----
from scipy import sparse
import pero_compact as pc

CHARS = list('ab. ') + ['​']
BLANK = len(CHARS) - 1


class FakeEngine:
    """What PageOCR calls: process_lines(lines) -> (transcriptions, logits, coords); every line reads 'ab ab.' with a clean matrix as wide as its crop's map covers."""
    characters = CHARS

    def __init__(self, crop):
        self.crop, self.seen = crop, []

    def process_lines(self, lines, sparse_logits=True, tight_crop_logits=False, no_logits=False):
        tr, lg, cos = [], [], []
        for l in lines:
            self.seen.append(l.id)
            t0 = (32 + self.crop.get_crop_inputs(l.baseline, l.heights, 32).shape[1]) // 4 - 8
            co = [8, 8 + t0]; frames = [BLANK] * (co[1] + 12)
            for i, c in enumerate('ab ab'):
                frames[8 + 2 + 3 * i] = CHARS.index(c)
            frames[co[1] + 2] = CHARS.index('.')
            row = np.full((len(frames), len(CHARS)), -5.0); row[np.arange(len(frames)), frames] = 5.0
            tr.append('ab ab.'); lg.append(row[:co[1] + 8]); cos.append(co)
        return tr, lg, cos


class FakeOcr:
    provides_ctc_logits = True

    def __init__(self, crop):
        self.ocr_engine = FakeEngine(crop)

    def process_page(self, img, pl):
        ls = list(pl.lines_iterator())
        for l, t, lg, co in zip(ls, *self.ocr_engine.process_lines(ls)):
            l.transcription, l.logits, l.logit_coords, l.characters = t, lg, co, CHARS
        return pl


class FakePero:
    def __init__(self):
        crop = EngineLineCropper(line_height=32, poly=2, scale=1)
        self.line_cropper = type('C', (), {'crop_engine': crop, 'process_page': staticmethod(lambda img, pl: pl)})()
        self.ocr, self.decoder = FakeOcr(crop), None

    def update_confidences(self, pl):
        for l in pl.lines_iterator():
            l.transcription_confidence = 0.9


def test_lines_from_a_page_document_are_read_and_come_back_under_their_ids_with_words_and_matrix():
    d = p2.page_to_tsdo(layout(), 'p', W, H, 'x')
    d['text_regions']['r000']['text_lines']['r000-l002']['baseline'] = d['text_regions']['r000']['text_lines']['r000-l002']['baseline'][:1]
    pl, lines, unread = p2.layout_from_tsdo(d, W, H, 'p')
    pp = FakePero(); p2.uncuttable(pl, pp.line_cropper.crop_engine, unread)
    body, blob = p2.run_read(pp, None, pl, 'p', W, H, 'JPEG', False, 'm', want=True)
    words = p2.merge_reading(d, body, lines, unread)
    assert pp.ocr.ocr_engine.seen == ['r000-l001', 'r001-l001'] and [(u['line'], u['why']) for u in unread] == [('r000-l002', p2.NO_BASELINE)]
    t = d['text_regions']
    assert t['r000']['text_lines']['r000-l001']['text'] == 'ab ab.' and t['r001']['text_lines']['r001-l001']['score'] > 0
    assert t['r000']['text_lines']['r000-l002']['text'] == '' and 'score' not in t['r000']['text_lines']['r000-l002']
    assert [w['text'] for w in words['r000-l001']] == ['ab', 'ab.'] and all(len(w['box']) == 4 for w in words['r000-l001'])
    got = {l['id']: l for r in body['regions'] for l in r['lines']}
    assert set(got) == {'r000-l001', 'r001-l001'} and 'logits' in got['r000-l001'] and blob is not None and len(blob) > 0
    out = p2.answer(d, words, unread, body['engine'])
    assert out['lines'] == 3 and out['unread'][0]['line'] == 'r000-l002'
    json.dumps(out)


def test_a_page_with_no_line_that_can_be_read_is_answered_without_asking_the_ocr():
    d = p2.page_to_tsdo(layout(), 'p', W, H, 'x')
    for r in d['text_regions'].values():
        for l in r['text_lines'].values():
            l['baseline'] = []
    pl, lines, unread = p2.layout_from_tsdo(d, W, H, 'p')
    pp = FakePero(); body, blob = p2.run_read(pp, None, pl, 'p', W, H, 'JPEG', False, 'm')
    assert lines == [] and len(unread) == 3 and pp.ocr.ocr_engine.seen == [] and blob is None
    assert p2.merge_reading(d, body, lines, unread) == {} and all(l['text'] == '' for r in d['text_regions'].values() for l in r['text_lines'].values())
