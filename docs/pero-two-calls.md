# PERO in two calls

The `pero` image (`images/models/bne/services/pero_service.py`) answers `POST /page/v2` (find the lines and read them, one call) and, beside it, two calls that do the two halves apart:

- `POST /lines`: body the page image (header `X-Page-Id`). Answer: an object with `tsdo` (the page document: regions with contour, lines with `baseline` and `contour`, no text, PERO's own ids), `lines` (how many) and `engine`.
- `POST /read`: multipart with `image` and `tsdo` (a page document with lines, from PERO or from any other finder). Answer: JSON with `tsdo` (the same page, every id as it came, `text` and `score` on each line read), `words` (`{line id: [{text, box: [x, y, w, h], wc}]}`), `unread` (`[{region, line, why}]`: the lines that could not be cut, with `no_baseline`, `no_contour`, `no_height`, `outside_page` or `crop_failed`), `lines`, `engine`.

`/read` takes the headers of `/page/v2` (`X-Reader`, `X-Logits`, `X-Logits-K`; with `X-Logits: true` the answer is the `application/x-pero-v2` body of the lines read plus the keys above, with the matrix as the blob) and two more: `X-Heights: contour` (default; the heights of a line are guessed from its contour, at ten fixed points along the baseline) or `image` (taken from the page's own height map), and `X-Heights-Scale`, a factor on them for trials.

`PERO_DEVICE` (default `cuda:0`) names the torch device, `cpu` for a machine without a card. `/page` and `/page/v2` are unchanged. Tests: `PYTHONPATH=<pero-ocr checkout> pytest images/models/bne/tests`; the trial against `/page/v2`: `images/models/bne/trial/pero_two_trial.py`.
