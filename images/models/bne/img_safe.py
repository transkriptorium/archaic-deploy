# source: archAIc printed-docs pipeline, runners/bne/img_safe.py, copied verbatim
"""Image decode that tolerates slightly corrupt JPEGs (21 Nov, Vicent): decode normally; on a PIL OSError ("broken data stream", truncated
file) decode again with ImageFile.LOAD_TRUNCATED_IMAGES = True and log IMAGE_TRUNCATED_OK <page id> to stderr. Returns (rgb_image, format, truncated)."""
import io, sys, time, threading
from PIL import Image, ImageFile
Image.MAX_IMAGE_PIXELS = None
_LOCK = threading.Lock()


def open_rgb(data, pid='?'):
    try:
        im = Image.open(io.BytesIO(data)); fmt = im.format; im.load(); return im.convert('RGB'), fmt, False
    except OSError:
        with _LOCK:
            ImageFile.LOAD_TRUNCATED_IMAGES = True
            try:
                im = Image.open(io.BytesIO(data)); fmt = im.format; im.load(); out = im.convert('RGB')
            finally:
                ImageFile.LOAD_TRUNCATED_IMAGES = False
        print(time.strftime('%Y-%m-%d %H:%M:%S'), 'IMAGE_TRUNCATED_OK', pid, file=sys.stderr, flush=True)
        return out, fmt, True
