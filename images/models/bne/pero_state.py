# source: archAIc printed-docs pipeline, runners/bne/pero_state.py, copied verbatim
"""Per-page reset of PERO's cross-page state. PERO's ParseNet keeps an adaptive-downsample value (last_downsample) from page to page, and its
region sorter breaks ties with random numbers, so without this a page's layout depends on the pages processed before it in the same process."""
import random
import numpy as np


def make_reset(pp):
    nets = [lp.engine.parsenet for lp in pp.layout_parsers if hasattr(getattr(lp, 'engine', None), 'parsenet')]

    def reset():
        for n in nets: n.last_downsample = n.init_downsample
        random.seed(0); np.random.seed(0)
    reset.nets = nets
    return reset
