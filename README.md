# archaic-deploy

Starts, configures and watches the model servers that archaic-recipes need: a vLLM server, a layout detector, PERO text recognition and an optional table-structure service. You declare them in one YAML file; archaic-deploy checks that they fit on the GPU, starts them as containers, waits until they answer, restarts the ones that die and stops the idle ones.

Version 0.3.1. Licence: PolyForm Noncommercial 1.0.0, see [Licence](#licence).

## Quick start

1. Check the file. Nothing is touched; the file is parsed and validated (names, ports, binds, GPU fractions).

   ```
   archaic-deploy --file examples/deployments.yaml check
   ```

   ```
   ok: 5 deployments, 2 hosts
   ```

2. Bring the `always_on` deployments up. `up` starts what is not running and waits until each is ready or failed; it exits 0 only when all are ready.

   ```
   archaic-deploy --file deployments.yaml up
   ```

   ```
   qwen-vl: starting
   layout: starting
   qwen-vl: loading
   layout: ready
   qwen-vl: ready
   ```

   `--wait-secs N` bounds the wait (default 1200); on expiry it fails and names what is still starting.

3. Ask for what you need. `need` finds a ready deployment that fits, starts an `on_demand` one if none is running, and prints its URL on stdout.

   ```
   archaic-deploy --file deployments.yaml need --service vllm --model Qwen/Qwen3-VL-8B-Instruct --min-context 32768 --wait-secs 600
   ```

   ```
   http://10.0.0.5:8300/
   ```

Other commands: `ls` (one row per deployment), `status <name>` (JSON), `stop <name>`, `logs <name> [--tail N]`, `url <name> [--wait-secs N]`. Errors go to stderr as `error: ...`, results to stdout, so `$(archaic-deploy need ...)` is safe. Exit codes: 0 ok, 1 error or not ready, 2 usage.

A one-shot `archaic-deploy up` starts containers and exits; it does not keep watching them. To have deployments restarted, idle ones stopped and `need` served over HTTP, run `archaic-deploy-server` and point the CLI at it with `--server`.

## From recipes

Instead of writing `deployments.yaml`, derive it from what the recipes need. `archaic-recipes requirements` supplies the needs, the shipped catalogue (`catalogue/catalogue.yaml`) the images and sizes, and a hosts file your machines and cards.

```
archaic-deploy render --recipes transcribe-pages --hosts hosts.yaml > deployments.yaml   # prints, touches nothing
archaic-deploy plan  --recipes transcribe-pages --hosts hosts.yaml                        # exit 0 nothing to do, 3 changes pending, 1 error
archaic-deploy apply --recipes transcribe-pages --hosts hosts.yaml                        # make the hosts match
```

`plan --json` and `plan --out plan.json` save the plan; `apply --plan plan.json` refuses when anything changed since. Safety rules: `apply` only stops containers carrying this fleet's label (the exact ones the plan names), never replaces a foreign container, moves and adoptions need `--allow-moves`, and deployments with active leases are left alone unless `--force-leases`. With `--server`, only lease counts are read from the server (they cover that server's own manager only); `apply` acts on the hosts and refuses to change deployments a running server manages, so stop the server first (a server endpoint that applies the file itself is the proper follow-up).

One machine with one GPU:

```
archaic-deploy render --recipes pages-ocr.yaml --hosts local.yaml > deployments.yaml && archaic-deploy up
```

with `local.yaml` like `examples/fleet-local.yaml`. Schemas, naming, placement and policy rules: [docs/deploy-from-recipes.md](docs/deploy-from-recipes.md). A real fleet's hosts file and catalogue overlay live outside this repo.

## Crates

| Crate | What it is |
|---|---|
| `archaic-deploy-core` | The model: deployments file, settings per service, readiness, the GPU fit check, the lifecycle (`Manager`: apply, adopt, reconcile, restart, idle stop), leases, `needs` and `ensure`/`resolve`. No I/O of its own. |
| `archaic-deploy-docker` | The container runtime on bollard: create, start, stop, state and logs of containers it labelled. |
| `archaic-deploy-agent` | `archaic-deploy-agent`, a small HTTP server that runs on a GPU host and starts containers for a remote manager, under a start policy. Reads the GPUs through NVML. Also the client the manager uses. |
| `archaic-deploy-server` | `archaic-deploy-server`, the manager as a service: applies the file, runs the reconcile loop, and serves the HTTP API (`/v1/deployments`, `/v1/needs/resolve`). |
| `archaic-deploy-cli` | The `archaic-deploy` command. |

`images/` holds the Dockerfiles of the three model-service images; see [images/README.md](images/README.md).

## Hosts

A deployment runs on a host. `kind: local` means the Docker daemon of the machine running the manager; `kind: agent` means an `archaic-deploy-agent` at a URL, with its key read from the environment variable named by `key_env` (it must start with `ARCHAIC_DEPLOY_KEY_`). An agent host must have a private, non-loopback `placement.bind`, because that is the address the service is reached on. On a single host without a private network, use the docker bridge address (usually `172.17.0.1`).

## Readiness

A deployment is `ready` only when it really answers, not when its container is up:

- Every service: `GET /health` returns success.
- vLLM: `GET /v1/models` also lists the declared model, and its `max_model_len` is at least the declared one. A different model or a shorter context is a mismatch: a container the server started is stopped, any other is left running, and the deployment fails with the reason. A mismatch is not retried automatically, because each retry would load the model again.
- Other services that report a model name must report the declared one.

States: `pending`, `starting` (container up, no health yet), `loading` (health up, model not listed yet), `ready`, `failed`, `stopped`. A deployment that is not ready after `start_timeout` (20 minutes) fails. A ready one whose `/health` fails for 10 minutes is restarted. `always_on` deployments that fail are restarted after 10 seconds, up to 5 times, then left `failed` with `gave up after 5 restarts` and the last reason. A `stopped` deployment (stopped by hand or by idle stop) is never restarted by the loop.

`on_demand` deployments start when a `need` asks for them. With `idle_stop_minutes` they stop after that long without use. A caller that holds a lease (`Manager::lease`) is use: a deployment with an open lease is never idle-stopped.

## Safety rules

- **Fit check.** Before a start, archaic-deploy reads the card's free memory and compares it with what the deployment asks for (a fraction of the card for vLLM, a fixed `gpu_memory_mib` for the others). If it does not fit, the start is refused and the error names the memory requested, the memory free and the processes holding it. Nothing running is stopped to make room. In the file, vLLM fractions on one GPU must sum to at most 1.0.
- **Private bind.** The agent, the server and every published container port bind a loopback, RFC1918 or unique-local address. `0.0.0.0` and public addresses are refused at parse time. Put the agent on a private network.
- **Keys.** The agent key and the server key are read from a file that must be mode 600 (the program refuses a file readable by group or others). Every route except the agent's `/healthz` needs `Authorization: Bearer <key>`. Keys are compared in constant time and never printed or logged.
- **The agent key is root-equivalent within the policy.** Whoever holds it can run any image the policy allows, with any mount the policy allows, on that host, and those mounts can be writable. The policy limits what that can be (below); it does not make the key harmless. Treat it like root on the host: mode 600, one key per agent, private network only, rotate it by restarting the agent with a new file.
- **Images are never pulled.** Pull them on the host first. Containers named like a deployment but not created by archaic-deploy are never replaced or stopped.

## Known limits

- Readiness treats a missing `max_model_len` in `/v1/models` as ready (older vLLM versions do not report it).
- `local` hosts need NVML and Docker on the machine running the command or server; v1 targets GPU hosts.
- **Whose container it is.** The server puts its name on every container it starts (label `archaic-deploy.started-by`). Only those does it ever stop or replace on its own: by the idle timer, after a hang, after a mismatch. Any other container with the deployment label is adopted, served while it answers as declared, and otherwise left running with the reason in `last_failure`; it is served again when it answers. Containers started by the `archaic-deploy` command, or before 0.3.1, are such ones until the server starts them anew: they are not restarted after a hang. `ours` in the status is false for them. Two servers that share a host must not share a deployment name: they would take each other's containers. An agent before 0.1.2 does not report labels, so after a restart of the server all its containers are.
- **Changes from outside.** Someone may change containers beside a running server. One they replaced, on another host too, is adopted at the next pass. One they removed was stopped by them. A crash leaves its container behind and is restarted; so is one stopped with `docker stop` and not removed.
- **The file** is read again before a start; an edit alone restarts nothing, and a new entry needs a restart of the server. A `start` fails when the declaration can't be used. A restart after a crash then uses the last good one and says so in `last_failure`. An entry that is no longer in the file is not started.
- A deployment someone stopped (`Status.held`) starts again only through `start`, `up`, or a container found running; no call starts it, `on_demand` or not. One stopped by its idle timer starts with the next call. The server does not remember it over its own restart; an embedding program can (`Manager::set_held`).
- The HTTP resolve (`POST /v1/needs/resolve`) takes no lease, so `idle_stop` can stop the deployment right after the answer. In-process callers should use `Manager::ensure_leased`.
- Commands other than `up` and the server only adopt running containers; they never start one.

## Agent

`archaic-deploy-agent --bind <private ip> --key-file <file> --allow-image-prefix <prefix>... [--allow-mount-root <dir>...] [--port 7070]`

- `--bind` must be a loopback, RFC1918 or unique-local address; `0.0.0.0` and public addresses are refused.
- `--key-file` holds the bearer key and must not be readable by group or others (mode 600). Every route except `/healthz` needs `Authorization: Bearer <key>`.
- `--allow-image-prefix` (repeatable, at least one): an image to start must begin with one of these. Each names a host followed by a `/` (`registry.example/archaic/deploy-`), so a look-alike host cannot match.
- `--allow-mount-root` (repeatable, none by default): host directories a container may mount. `/`, paths with `..` and any `docker.sock` are always refused.
- Published ports must bind a private address, and containers must carry the archaic-deploy label. Stop, state and logs only reach containers archaic-deploy created; others answer 404.

A deployment whose image is absent on the host fails to start with "No such image". Threat model: the key is root-equivalent within this policy and no further. Anyone holding it can run any allowed image with any allowed mount on the host, so keep it in a mode 600 file, give each agent its own key, and keep the listening address on a private network. The policy bounds a leaked key, with two limits. First, the check pins the final path of a mount, not the directories above it: swapping an intermediate directory between the check and Docker's mount is an accepted race. Second, the docker socket is refused by file name, so never make a directory that contains it (for example `/run` or `/var/run`) a mount root.

### Figures, and an agent that only tells

`GET /v1/figures` says what the machine and its containers use, as read in the background every 10 s: operating system, kernel, uptime, processor (model, cores, use), RAM, the disks of the `--disk` folders (default `/`), each NVIDIA card (name, use, memory, temperature) and every running container of the machine, not only the managed ones (name, published ports, start, RAM, processor, card memory). What can't be read is `null`, never 0; `cards: []` means the machine has none. Processor use compares two readings, so a container has none in the first.

`archaic-deploy-agent --read-only --bind <private ip> --key-file <file> [--disk <dir>...] [--port 7070]` serves that and `/healthz` and nothing else: there is no route to start, stop or list a container or to read a log, whoever holds the key. It needs no image prefix and starts on a machine without a card. The program itself still talks to the Docker daemon, which is root on the host, so run it on the host or in a container of its own, never inside a program that faces the internet; that one gets the key, which opens only the figures. Card memory per container needs the machine's own process numbers: run the agent on the host, or its container with `--pid host`; else it is `null`.

A node answers the same on `GET /node/v1/figures` inside the tunnel. It is not part of the heartbeat, because a control of 0.3.1 or before refuses a heartbeat with a field it does not know. A program that only wants to know its own machine uses `archaic_deploy_agent::Sampler` without containers; in a container it sees the machine's RAM, processor, kernel and uptime, the disks of mounted folders, and the operating system when the machine's `/etc/os-release` is mounted read-only at `/host/os-release`.

The operator key is root-equivalent too: `POST /v1/deployments` can name any image, mounts, env and args. Through an agent that is bounded by the agent's policy; on a `kind: local` host there is no agent policy, so it is root on the manager host. Both the agent and the server speak plain HTTP with no TLS: run them only on a trusted private network or behind a TLS proxy. The server and the CLI also accept their key from `ARCHAIC_DEPLOY_SERVER_KEY` without any mode check, so prefer a mode 600 key file.

## Node

`archaic-deploy-node run --allow-registry <host[:port]> [--allow-mount-root <dir>...] [--allow-rw-root <dir>...] [--registry-auth-file <file>]`

The node enforces its policy on every container start, whatever asked for it. Its threat model is a compromised control:

- Images come from exactly the `--allow-registry` host and end in `@sha256:` plus 64 lowercase hex characters. The host must contain a `.` or a port, or be `localhost`, so that nothing falls back to Docker Hub with the registry credentials. The auth file holds `user:password` and must be mode 600.
- Published ports bind loopback only. Labels other than `archaic-deploy.*` are refused, and the node stops, inspects or reads logs only of containers carrying its own fleet label.
- Mounts. No mount path may contain a symlink anywhere, and the node checks every mount again right before the container is created.
  - `--allow-mount-root` directories are read-only roots: anything inside them may be mounted, but only read-only.
  - `--allow-rw-root` directories hold the only writable mounts. Each one is exactly `<root>/<deployment>`, and the node creates it if it is missing.
  - No mount may lie inside a writable root other than its own directory, and roots may not nest.
  - Roots may not hold, sit in or contain `/proc`, `/sys`, `/dev`, `/run` or Docker's data root (asked of the daemon at start).
  - So no container can write above any mount source, and the agent's intermediate-directory race is closed on a node.
- Every container joins the node's own bridge network `archaic-deploy-node`, which has `com.docker.network.bridge.enable_icc=false`. Containers cannot reach each other. Known limit: `enable_icc=false` does not block traffic from a container to the host (through the bridge gateway, which reaches services listening on `0.0.0.0`), to the LAN or to metadata addresses. Block that with host firewall rules (`DOCKER-USER`) for the network's subnet, as the rollout runbook does.

The node takes plans only over its tunnel to the paired control, one phase at a time (a second gets 409). It checks the whole desired set against the policy before touching anything, takes its fleet from `control.json` and its live and foreign containers from the local Docker, pulls every image by digest (each pull gives up after `--pull-timeout-secs`, 1800 by default, and reconciling goes on meanwhile), and keeps the last accepted set in `desired.json`. While a phase changes containers, crash-restart waits for it, at most the start timeout (1200 s by default); start and stop get 409 only while a phase runs. After a restart it adopts the running containers whose spec hash matches, without restarting them. While the control is unreachable it keeps its services, restarts crashed ones per their policy and accepts no plan; the control's leases hold off idle-stop and are dropped when the tunnel ends.

Keys rotate both ways. `archaic-deploy-node rotate`, a request from the control or a node key older than 365 days makes a next key (mode 600) that the node announces and moves to once the control acknowledges it and a reconnect on it succeeds; the old key is then deleted, and a failed switch leaves the old key working. The control's next key is pinned beside the current one until the node meets it in a handshake. The node image is `crates/node/Dockerfile`; run it on the host network with every mount root at its host path. Pairing, the container, the systemd unit (`RestartPreventExitStatus=3`, the exit code after the control unpaired the node) and the rotation protocol are in [docs/node.md](docs/node.md).

## Server

`archaic-deploy-server --deployments <file> [--bind <private ip>] [--port 7071] [--key-file <file> | ARCHAIC_DEPLOY_SERVER_KEY]`

It applies the file at start (adopting containers it already labelled instead of starting second ones), then reconciles every 15 seconds. A host that is down or a declaration that is wrong is reported on stderr and does not stop the server. On SIGTERM it stops serving within 10 seconds and leaves the containers running. The CLI talks to it with `--server http://<ip>:7071 --key-file <operator key file>`.

## Images

`images/` builds the `pero`, `layout`, `tatr` and `kraken` images. Weights are not baked in: one host directory is mounted at `/data`, owned by UID 1000 (the images run as the non-root user `svc`; `bne/` under it must be writable for PERO). `images/sync-models.sh <archaic-recipes checkout> [--apply]` shows or recopies the model scripts and records the source commit in `images/models/SOURCE`. The images are published in a private registry; `registry.example/archaic/deploy-<name>` stands for it, pinned by digest in `images/images.lock`, and the real host comes from a private catalogue overlay (`--catalogue`). Without access, build them from `images/*/Dockerfile` with the documented command and point your deployments file at your own tags. Details and the build commands are in [images/README.md](images/README.md); the first run on a GPU host follows [docs/gpu-checklist.md](docs/gpu-checklist.md).

## Licence

archaic-deploy is licensed under the PolyForm Noncommercial License 1.0.0; see LICENSE.md.

- Non-commercial use is free: research, the non-commercial work of archives and libraries, and personal use.
- Any commercial use needs a commercial licence from Transkriptorium. That includes offering services built on it and building competing products.
