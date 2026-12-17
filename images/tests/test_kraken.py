"""Run through tests/run.sh kraken: starts the built image and posts a synthetic ruled page (drawn here, no real page)."""
import http.client
import io
import json
import os
import subprocess
import time
import unittest

from PIL import Image, ImageDraw

IMAGE = os.environ["IMAGE"]
PORT = 18765


def synthetic_page():
    im = Image.new("L", (900, 700), 255)
    d = ImageDraw.Draw(im)
    for i in range(12):
        y = 80 + i * 45
        d.line([(60, y + 12), (840, y + 12)], fill=0, width=1)
        d.text((70, y - 4), "Lorem ipsum dolor sit amet consectetur adipiscing elit sed do", fill=0)
    buf = io.BytesIO()
    im.convert("RGB").save(buf, "PNG")
    return buf.getvalue()


def call(method, path, body=None, headers=None):
    c = http.client.HTTPConnection("127.0.0.1", PORT, timeout=300)
    c.request(method, path, body, headers or {})
    r = c.getresponse()
    return r.status, r.getheader("X-Page-Id"), json.loads(r.read())


class Kraken(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.cid = subprocess.check_output(
            ["docker", "run", "-d", "--rm", "-p", f"127.0.0.1:{PORT}:8000", IMAGE]
        ).decode().strip()
        for _ in range(60):
            try:
                if call("GET", "/health")[0] == 200:
                    return
            except OSError:
                time.sleep(1)
        subprocess.run(["docker", "stop", cls.cid], capture_output=True)
        raise RuntimeError("service did not come up")

    @classmethod
    def tearDownClass(cls):
        subprocess.run(["docker", "stop", cls.cid], capture_output=True)

    def test_kraken_page_lines_shape(self):
        code, pid, body = call("POST", "/page", synthetic_page(), {"X-Page-Id": "p1"})
        self.assertEqual((code, pid), (200, "p1"))
        self.assertGreaterEqual(len(body["lines"]), 1)
        for ln in body["lines"]:
            self.assertGreaterEqual(len(ln["polygon"]), 3)
            self.assertGreaterEqual(len(ln["baseline"]), 2)

    def test_not_an_image_is_400(self):
        self.assertEqual(call("POST", "/page", b"nope")[0], 400)


unittest.main()
