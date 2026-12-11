# GPU checklist

The manual first run of archaic-deploy 0.1.0 on a real GPU host, for the operator of that host. The automated tests use fakes; nothing in them has loaded a model. Run every step in order and stop at the first one that does not show the expected output.

Placeholders: `<ip>` is the host's private address, `<data>` the host directory that holds the model weights (see `images/README.md`), `<tag>` an image tag. The host needs Docker with the NVIDIA runtime, one NVIDIA GPU (the example assumes 48 GB; on 24 GB lower the vLLM `gpu_memory_utilization`), and the weights under `<data>` and `/srv/hf-cache`.

## 1. Build the three images

From `images/`:

```
docker build -f pero/Dockerfile   -t ghcr.io/transkriptorium/archaic-deploy-pero:<tag>   .
docker build -f layout/Dockerfile -t ghcr.io/transkriptorium/archaic-deploy-layout:<tag> .
docker build -f tatr/Dockerfile   -t ghcr.io/transkriptorium/archaic-deploy-tatr:<tag>   .
```

Expected: each build ends with `naming to ghcr.io/transkriptorium/archaic-deploy-<name>:<tag>` and exit status 0. A failed `sed` or `grep -q "0.0.0.0"` line in a build is a bug, report it.

Make `<data>/bne` writable by UID 1000 (`chown 1000:1000 <data>/bne`) and `docker pull vllm/vllm-openai:v0.11.0`.

## 2. Fill `images/images.lock`

```
docker push ghcr.io/transkriptorium/archaic-deploy-pero:<tag>      # likewise layout, tatr
docker inspect --format '{{index .RepoDigests 0}}' ghcr.io/transkriptorium/archaic-deploy-pero:<tag>
```

Expected: `ghcr.io/transkriptorium/archaic-deploy-pero@sha256:<64 hex>`. In `images/images.lock` replace `PENDING` on each row with that `sha256:...` digest, and replace `REPLACE_AT_RELEASE` in `examples/deployments.yaml` with the same digests. Then `cargo test -p archaic-deploy-core --test images`, expected `test result: ok`.

## 3. Start the agent

```
head -c 32 /dev/urandom | base64 > agent.key && chmod 600 agent.key
export ARCHAIC_DEPLOY_KEY_GPU1="$(cat agent.key)"
archaic-deploy-agent --bind <ip> --key-file agent.key \
  --allow-image-prefix ghcr.io/transkriptorium/archaic-deploy- \
  --allow-image-prefix vllm/vllm-openai: \
  --allow-mount-root <data> --allow-mount-root /srv/hf-cache &
curl -s http://<ip>:7070/healthz
```

Expected: `ok`. Also `chmod 644 agent.key` then restarting the agent must fail with `readable by group or others (mode 644)`; set it back to 600. Edit `examples/deployments.yaml` into `deployments.yaml`: the agent host URL `http://<ip>:7070`, every `bind: <ip>`, paths for `<data>`.

## 4. Check and bring up vLLM, layout and PERO

```
archaic-deploy --file deployments.yaml check
```

Expected: `ok: 5 deployments, 2 hosts`.

```
archaic-deploy --file deployments.yaml up
```

Expected: lines `<name>: starting`, then `qwen-vl: loading` (health is up, model not listed yet), then `<name>: ready` for qwen-vl, layout, pero-8401, pero-8402, pero-8403; exit status 0 (`echo $?`). Loading the model takes minutes.

```
curl -s http://<ip>:8300/v1/models | grep -o '"max_model_len":[0-9]*'
archaic-deploy --file deployments.yaml ls
nvidia-smi --query-gpu=memory.used,memory.total --format=csv
```

Expected: `"max_model_len":49152`; every row `ready` with a URL; used memory near the budget in the example's comment (about 37500 MiB of 49152). Containers keep running after `up` exits (`docker ps` shows five labelled containers); note their ids.

## 5. Fit refusal

Add to `deployments.yaml` a second vLLM deployment that cannot fit beside the others:

```yaml
  - name: qwen-vl-b
    service: vllm
    image: "vllm/vllm-openai:v0.11.0"
    settings: {model: Qwen/Qwen3-VL-8B-Instruct, max_model_len: 8192, gpu_memory_utilization: 0.40}
    placement: {host: gpu1, gpu: 0, port: 8310, bind: <ip>}
    policy: {kind: on_demand}
```

```
archaic-deploy --file deployments.yaml up qwen-vl-b; echo "exit $?"
```

Expected on stderr: `error: ... GPU 0: <N> MiB requested, <M> MiB free; held by ...` listing the processes that hold the memory, and `exit 1`. `docker ps` still shows the same five container ids: nothing was stopped.

## 6. Adoption by the server

```
head -c 32 /dev/urandom | base64 > server.key && chmod 600 server.key
archaic-deploy-server --deployments deployments.yaml --bind <ip> --key-file server.key &
archaic-deploy --server http://<ip>:7071 --key-file server.key ls
docker ps --format '{{.ID}} {{.Names}}'
```

Expected: the five deployments `ready` within one reconcile (15 seconds) and the same container ids as in step 4, no second `qwen-vl` container and no start in the server's stderr.

## 7. Readiness failure and restart

```
docker kill <qwen-vl container id>
archaic-deploy --server http://<ip>:7071 --key-file server.key ls
```

Expected: `qwen-vl` shows `failed` with the exit as last failure, then within about 30 seconds `starting`, `loading` and `ready` again with a new container id (`always_on` restart). Repeat `ls` to watch.

## 8. Idle stop of an on_demand deployment

Change `qwen-vl-b` to `policy: {kind: on_demand, idle_stop_minutes: 2}` and `gpu_memory_utilization: 0.10` (it fits in what is left), and restart the server. Then:

```
archaic-deploy --server http://<ip>:7071 --key-file server.key up qwen-vl-b
archaic-deploy --server http://<ip>:7071 --key-file server.key ls
```

Expected: `qwen-vl-b: starting`, `loading`, `ready`. Make no request to it. After 2 to 3 minutes `ls` shows `qwen-vl-b` as `stopped` and its container is gone from `docker ps`; the always_on deployments are untouched. Finally

```
archaic-deploy --server http://<ip>:7071 --key-file server.key need --service vllm --model Qwen/Qwen3-VL-8B-Instruct --min-context 8192 --wait-secs 900
```

Expected: `http://<ip>:8300/` on stdout at once (the running qwen-vl already satisfies the need, so no second model is loaded).

## 9. Stop

```
for n in qwen-vl layout pero-8401 pero-8402 pero-8403; do archaic-deploy --server http://<ip>:7071 --key-file server.key stop $n; done
kill %1 %2        # server and agent, or stop them as you started them
docker ps -a --filter label=archaic-deploy
```

Expected: each `stop` prints `<name>: stopped`; no archaic-deploy container remains; `nvidia-smi` shows the memory released.

## Result

Record for each step pass or fail, the first failing output, and the built digests. Retiring any older start script on the host happens only after every step passes and is a separate operator decision.
