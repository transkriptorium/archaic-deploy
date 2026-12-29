# Model service images

Four images for the print pipeline's model services: `pero` (text recognition), `layout`
(PP-DocLayout_plus-L), `tatr` (table structure) and `kraken` (baseline line segmentation, CPU). Each runs one HTTP service, started as
`python -I <script> <port>`; the port is the container's first argument (`CMD ["8000"]`, and
`archaic-deploy` passes the placed port). The services bind `0.0.0.0` inside the container
(the Dockerfile rewrites the loopback bind), so publish them only on a private address, which
`placement.bind` does.

Weights are never baked in. They come from one host directory mounted at `/data`
(`PRINTAIC_ROOT=/data`):

| Path under the mount | Used by | Contents |
|---|---|---|
| `models/pero/pero_eu_cz_print_newspapers_2022-09-26/` | pero | PERO model directory (`config.ini`, `ParseNet_*.pt`, `OCR_*.pt`, `ocr_engine.json`) |
| `models/paddlex/` | layout | PaddleX cache holding `official_models/PP-DocLayout_plus-L` |
| `models/hf/` | tatr | Hugging Face cache holding `microsoft/table-transformer-structure-recognition-v1.1-all` (`HF_HUB_OFFLINE=1`, so it must be present before start) |
| `bne/` | pero | scratch directory for `/page` (the v1 ALTO reply) only; pero creates it on the first `/page` request. `/page/v2` writes no file, so a deployment that calls only v2 can mount `/data` read-only and run the container `--read-only` |

layout and tatr may mount it read-only. Environment: `PERO_RSS_MAX_GB` (pero, default 30; the
service restarts itself above it), `PERO_TRIM_EVERY` (pero, default 8: `gc` and `malloc_trim` run every N pages, and always above the RSS limit; 1 is after every page), `PERO_OCR_MAX_PX` (pero, default 30720: line pixels per recognition batch; pero-ocr's own 3840 is 3x slower at the same accuracy), `PERO_MODEL_DIR` (pero, default `$PRINTAIC_ROOT/models/pero/pero_eu_cz_print_newspapers_2022-09-26`: the base model's directory, laid out as PERO's released models with `config.ini`, `ocr_engine.json` and the checkpoints they name; its directory name is the base reader's id), `PERO_READERS` (pero, default none: extra line-reader checkpoints as `id=path[,id=path...]`, PERO TorchScript files with the base model's charset, loaded once; a request picks one with the header `X-Reader: <id>` on /page and /page/v2, X-Logits unchanged; no header, `base` or the base model's directory name is the base reader; an unknown id is a 400; `/health` lists `readers` when the variable is set, and the v2 JSON names the one used in `engine.model`; each reader adds one model to the GPU memory, about 70 MB for the printed reader; requests for different readers serialise on the service lock, as all requests do; a bad value stops the service at start with a one-line message), (a v2 request with `X-Logits: true` gets the recognition matrix as a binary part, `application/x-pero-v2`; `X-Logits-K` sets the classes kept per frame, default 3, at most 8; a line's matrix runs from `logit_coords[0]` to `logit_coords[1]`, or further, up to the line's own 8 frames of right padding, when PERO's greedy reading of the row has a non-blank frame there (a final `.` often does: PERO's text is read from the whole padded row); `fx`/`fy` continue along the baseline at the frame spacing for those frames, and the v2 word boxes are aligned on the same frames), `MALLOC_ARENA_MAX=2` is set by the service itself. tatr takes an
optional second argument (a different Hugging Face repo).

The images run as a non-root user `svc` (UID/GID 1000; override with `--build-arg UID=... --build-arg GID=...`).
The host's `bne/` directory under the mount must be writable by that UID, or pero cannot create its scratch directory.
layout's `/data` mount is read-only in the examples; if PaddleX writes cache metadata there, make it
writable (to be confirmed on the first GPU run). The images do not unset `LD_LIBRARY_PATH`: the CUDA base images need it.

`models/SOURCE` records the archaic-recipes commit the scripts were copied from; `sync-models.sh <checkout>` diffs
them against a checkout, and `--apply` recopies them and updates `SOURCE`.

## Build and push

The published images live in a private registry, written `registry.example/archaic/deploy-<name>` here, at most two versions each. Without access, build them yourself with the commands below and point your deployments file (and `--allow-image-prefix`) at your own tags.

The build context is this directory. The GPU stack is not needed to build, but a GPU and the
NVIDIA container runtime are needed to run.

```
docker build -f pero/Dockerfile   -t registry.example/archaic/deploy-pero:<tag>   .
docker build -f layout/Dockerfile -t registry.example/archaic/deploy-layout:<tag> .
docker build -f tatr/Dockerfile   -t registry.example/archaic/deploy-tatr:<tag>   .
docker build -f kraken/Dockerfile -t registry.example/archaic/deploy-kraken:<tag> .
docker push registry.example/archaic/deploy-<name>:<tag>
```

Base images are pinned by digest; `images.lock` lists, per image, the base digest and the built
digest. CI checks the pins and the lock but never builds.

## What an image says about itself

One label, `archaic-deploy.service`, holds JSON (at most 16 KiB) that a catalogue reads from the registry without fetching the image:

```json
{"schema": 1, "name": "lines", "version": "0.2.0",
 "title": {"en": "Line reader", "es": "Lector de líneas"},
 "path": "/page", "inputs": {"image": "image"}, "outputs": {"page": "doc"},
 "health": "/health",
 "memory": {"cpu": {"ram_mib": 4000}, "gpu": {"ram_mib": 3000, "gpu_mib": 2500}},
 "model": {"required": true, "tasks": ["line-reading"], "formats": ["torch"], "architectures": ["crnn"],
           "max_mib": 2000, "path": "/models/current", "args": ["--model", "{path}"], "env": {}},
 "settings": [{"name": "LINES_BATCH", "type": "int", "default": "16", "doc": {"en": "Lines read at once."}}]}
```

`schema`, `name`, `version` and `memory` are required. `memory.cpu` or `memory.gpu` left out: it does not run that way. `model` left out: it serves no model of ours; `{path}` in its `args` and `env` is the folder in the container where the model's files are. `files` (optional) says which of a model's files it takes, by path from the model's folder, with one `*` allowed in a name (`["*.ckpt", "config.yaml", "artifacts/*.ckpt", "artifacts/config.yaml"]`, as a model logged by MLflow holds them); the others of its folder, such as code, a pickled program and environment files, are never sent. Left out: all of them. A setting is an environment variable; its type is `text`, `int`, `float` or `bool`. Fields a reader does not know are ignored. An image that carries one of the deployer's own container labels (`archaic-deploy.deployment`, `.fleet`, `.spec-hash`, `.started-by`) is refused.

Pass it when building: `docker build --label "archaic-deploy.service=$(cat service.json)" ...`. The images here don't carry one yet.

## kraken

`POST /page` (image body, optional `X-Page-Id`) answers `{"lines":[{"polygon":[[x,y],...],"baseline":[[x,y],...]}]}` in integer page pixels, from kraken's bundled `blla` model on the CPU; `GET /health`. It needs no mount and no GPU. `KR_BL_TOL` (default 3) is the baseline simplification tolerance; 3 is kraken's own and gives mostly two-point baselines, 1 keeps the curve. `KR_PARTS` (default 10) worker processes share the port, each with `KR_THREADS` (default 4) torch threads. Pinned to kraken 5.3.0 on torch 2.7.1 (CPU wheels). `KR_PAGE_S` (default 180) is the seconds one attempt may take: a page that exceeds it is retried once at half size (coordinates scaled back), then answered with 504. Test: `images/tests/run.sh kraken` (needs docker; draws its own page).

## Agent policy

The agent only starts images and mounts it was told about. For these images start it with
`--allow-image-prefix registry.example/archaic/deploy-` and
`--allow-mount-root <the host directory mounted at /data>`.

## Requirements

`<name>/requirements.txt` holds the exact versions the services were validated with (pero and
tatr: Python 3.11 and 3.12, torch 2.11.0+cu128; layout: Python 3.12, paddlepaddle-gpu 3.4.0 for
CUDA 12.9, paddleocr 3.7.0). The CUDA libraries come from the pinned `nvidia-*` wheels; the
NVIDIA runtime supplies the driver.
