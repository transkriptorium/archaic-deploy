"""CPU test for the PERO v2 matrix slice. Uses pero_ocr's own TextLine and cropper with synthetic logits (no torch, no GPU):
PYTHONPATH=<pero-ocr checkout> pytest images/models/bne/tests   (skipped when pero_ocr cannot be imported)."""
import os, sys
import numpy as np, pytest
from scipy import sparse

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
pytest.importorskip('pero_ocr.core.layout')
from pero_ocr.core.crop_engine import EngineLineCropper
from pero_ocr.core.layout import PageLayout, RegionLayout, TextLine
import pero_compact as pc

W, H = 1000, 500
CHARS = list('ab. ') + ['​']   # blank last, as PytorchEngineLineOCR
BLANK = len(CHARS) - 1


def greedy(cls):
    out, prev = [], None
    for c in cls:
        if c != prev and c != BLANK: out.append(CHARS[c])
        prev = c
    return ''.join(out)


def test_a_final_mark_in_the_right_padding_is_in_the_slice():
    crop = EngineLineCropper(line_height=32, poly=2, scale=1)
    xs = np.linspace(100, 400, 5); base = np.stack([xs, np.full(5, 200.0)], 1)
    poly = np.array([[100, 180], [400, 180], [400, 210], [100, 210]], float)
    line = TextLine(id='l', baseline=base, polygon=poly, heights=np.array([20, 8]), transcription='ab ab.', characters=CHARS)
    t0 = (32 + crop.get_crop_inputs(line.baseline, line.heights, 32).shape[1]) // 4 - 8   # the tight frames the cropper map covers
    co = [8, 8 + t0]
    # the padded row: 8 padding frames, the line, then 8 + 4 more; PERO reads "ab ab" in the line and the "." 3 frames past co[1]
    frames = [BLANK] * (co[1] + 12)
    for i, c in enumerate('ab ab'): frames[8 + 2 + 3 * i] = CHARS.index(c)
    frames[co[1] + 2] = CHARS.index('.')
    frames[co[1] + 10] = CHARS.index('a')   # past the line's own padding: another line's width in the batch, never read
    row = np.full((len(frames), len(CHARS)), -5.0); row[np.arange(len(frames)), frames] = 5.0
    assert greedy(row[co[0]:co[1]].argmax(1)) == 'ab ab'   # the bug: the tight slice loses the final mark
    assert pc.slice_end(row, co) == co[1] + 3
    line.logits, line.logit_coords = sparse.csc_matrix(row[:co[1] + 8]), co
    pl = PageLayout(id='p', page_size=(H, W)); r = RegionLayout('r1', np.array([[90, 150], [710, 150], [710, 400], [90, 400]], float))
    r.lines = [line]; pl.regions = [r]
    blob = bytearray()
    out = pc.compact_page(pl, 'p', W, H, 'JPEG', False, pc.engine_info('m'), dense={'l': pc.tap_slice(row, co)}, crop_engine=crop, k=3,
                          alphabet=CHARS, blob=blob)
    lg = out['regions'][0]['lines'][0]['logits']; T, k = lg['frames'], lg['k']
    idx = np.frombuffer(bytes(blob[lg['off']:lg['off'] + 2 * T * k]), '<u2').reshape(T, k)
    assert T == t0 + 3 and greedy(idx[:, 0]) == line.transcription
    # the extra frames continue the baseline at the frame spacing
    fx = lg['fx']; assert len(fx) == len(lg['fy']) == T and abs((fx[-1] - fx[-2]) - (fx[t0 - 1] - fx[t0 - 2])) <= 1 and fx[-1] > fx[t0 - 1]
    # the words align with the mark too (no equal-width fallback, which has wc 0)
    words = out['regions'][0]['lines'][0]['words']
    assert [w['text'] for w in words] == ['ab', 'ab.'] and all(w['wc'] for w in words)
