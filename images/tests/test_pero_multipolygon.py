"""Run inside the pero image:
docker run --rm -v "$PWD/tests:/t:ro" --entrypoint python <image> -I /t/test_pero_multipolygon.py
A MultiPolygon region (two disjoint text blocks) must not raise in pero-ocr's region builder."""
from types import SimpleNamespace

import numpy as np
from pero_ocr.layout_engines.cnn_layout_engine import LayoutEngine
from shapely.geometry import MultiPolygon, box

two_blocks = MultiPolygon([box(0, 0, 10, 10), box(50, 50, 60, 60)])
engine = SimpleNamespace(filter_polygons=lambda polygons, textlines: [two_blocks])
line = np.array([[0, 0], [10, 0], [10, 10], [0, 10]], float)
out = LayoutEngine.clustered_lines_to_polygons(engine, [line], np.array([0]))
assert len(out) == 2, out
print("ok")
