# Running a node

`archaic-deploy-node` runs one host's deployments for a remote control. It dials out to the control, so the host needs no open port. The examples use the node `node1`, the control `control.example:7443` and the registry `reg.test`.

## Pair

The control's admin creates a pairing for `node1` and hands over the bundle (`archaic-pair-v1.` followed by base64). It is valid for one hour and works once.

```
archaic-deploy-node pair archaic-pair-v1.eyJjb250cm9s...
```

```
paired as node1 in fleet fleet-a
```

The node makes its key, proves it to the control and pins the control's key. The state directory (`--state-dir`, `ARCHAIC_NODE_STATE_DIR`, default `/var/lib/archaic-deploy-node`, mode 700) then holds `node.key` (mode 600), `node.crt` and `control.json`. Pairing refuses to start over the state of an earlier pairing: run `unpair` first.

## Run

```
archaic-deploy-node run --allow-registry reg.test \
  --allow-mount-root /srv/models --allow-rw-root /srv/work \
  --registry-auth-file /etc/archaic-deploy-node/registry-auth
```

The node keeps one tunnel to the control up, heartbeats every 5 s and takes plans only over that tunnel. It enforces its policy on every container start (see the README's Node section). While the control is unreachable it keeps its services running and redials with a backoff from 1 s to 60 s.

### As a container

`crates/node/Dockerfile` builds the image from the repository root:

```
docker build -f crates/node/Dockerfile -t archaic/deploy-node:dev .
```

The node drives the host's Docker daemon through its socket, so every path it names is a path on the host. Three rules follow:

- Mount every `--allow-mount-root` and `--allow-rw-root` into the node container at the same path as on the host (`-v /srv/models:/srv/models:ro`, `-v /srv/work:/srv/work`). The node checks mounts, creates the writable per-deployment directories and measures free disk on those paths, and the daemon mounts the same paths into the services.
- Use the host network (`--network host`). Services publish on the host's `127.0.0.1`, and the node reaches them there for readiness and `/svc`.
- Give it the GPUs (`--gpus all`) so the NVIDIA container toolkit mounts the driver library. Without it the node reports no cards. On a CPU-only host drop `--gpus all`: it fails where the NVIDIA runtime is not installed.

- For the figures below: `--pid host`, because the driver and Docker number processes as the machine does; without it the card memory of each container is not known. And the machine's `/etc/os-release` at `/host/os-release`, read-only; without it the operating system is not known. Everything else works without the two.

The image runs as root because it drives the Docker socket, which is root-equivalent anyway.

The state directory is a host directory mounted at the same path. Run `pair`, `unpair` and `rotate` with the same mounts (`rotate` can also run through `docker exec` in the running node container).

### A service without a container

A node keeps every service it was told to run, with its port, until a plan stops its container. A service that rests, or that never got a container, has none, so no plan can take it away. For that the control sends `DELETE /node/v1/deployments/{name}` over the tunnel. The node asks its runtime at that moment whether there is a container of that service, in any state. If there is, the answer is 409 `has_container` and nothing changes: this never stops or removes one. While a phase of a plan runs it is 409 `applying`; 404 `unknown_deployment` for a service that this node was not told to run. When `desired.json` can't be written it is 500 `disk`, and nothing changes. A control that hangs up in the middle leaves nothing half done: the node brings it to its end.

The start and the stop of a service go through in the same way when the control hangs up; who asks for another change meanwhile gets 409 `applying`. A node that itself ends while Docker is making a container can leave one behind that was created and never runs, also after the service was forgotten. It holds no port; the heartbeat names it, and a plan removes it.

A node before this version knows no such call and answers 404 without a code. So only 404 with `unknown_deployment` means that it is forgotten. A control before this version never makes it.

### A change without a gap

When a new container of a service is ready, the calls that go through the node (`/svc`) change over to it at once. The old one gets no new calls, ends those it has, and is stopped after the last one. `--drain-secs` (600) is the longest that takes; then it is stopped, and the calls it still has are cut.

- No `force_leases` is needed for such a change, also when somebody is using the service.
- As long as the new one cannot take calls, because it crashed say, the old one does the work and is not stopped. A service that somebody stopped by hand gets no calls, from the old one either.
- When the old content is wanted again meanwhile, its container goes on; none is started.
- When Docker does not get it stopped ("did not receive an exit event"), it runs on and is tried again, after 5 seconds and then after longer pauses. The node's log names it; `docker rm -f` with that name removes it when nothing else does.
- The heartbeat says in `draining` which containers these are, how many calls each still has, and until when. A plan leaves them out: they go by themselves, but hold their memory until then.
- The node remembers them in `draining.json`. When it is started again, their calls are gone, as they went through the node, and they are stopped.
- That holds for a new container beside the old one on the same node. A move to another node, a deletion, and a change with `--stop-first` are as before. So is `apply` from the command line, as callers reach those services without a node.

### Host firewall and writable mounts

The node's containers share the bridge `archaic-deploy-node` with container-to-container traffic off. That bridge still reaches the host, the LAN and metadata addresses, so block it with host firewall rules for the network's subnet (`docker network inspect archaic-deploy-node`), in `DOCKER-USER` for forwarded traffic and in `INPUT` for traffic to the host. Open the control's node port only to the node IPs.

Closed services without a way out (below) are on a second bridge, `archaic-deploy-node-closed`, which Docker keeps from every other network. The host itself is on it, so refuse what comes from its subnet in `INPUT` too, except answers (`-m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT` first): the node connects to these containers, never they to the host.

A writable mount is allowed only at `<rw root>/<deployment>` (`--allow-rw-root`); a catalogue entry with any other writable host path is refused when the plan is applied. Give each such service a read-only mount for shared data and one writable path named after the deployment. A catalogue mount `host_path` may contain `{deployment}`, which placement replaces with each replica's name, so one entry serves every replica:

```yaml
services:
  myservice:
    replicas: 3
    mounts:
      - {host_path: /srv/models/myservice, container_path: /data, read_only: true}
      - {host_path: "/srv/work/{deployment}", container_path: /work, read_only: false}
```

Here the replicas get `/srv/work/myservice-0`, `-1` and `-2`. `{deployment}` is the only placeholder; a catalogue with any other `{...}` in a mount path is refused when loaded. The node creates each directory as root: create them first with the owner the service's user needs.

With `scratch: true` on such a mount each container gets an empty folder of its own in it, `/srv/work/myservice-0/<digits>`, and the node removes that folder with the container. Use it only when nothing in the folder is worth keeping. A change can then run beside the old container; without it both would write to one folder, so the old one has to stop first. The folder has the owner of `/srv/work/myservice-0`, which itself is never removed. A container that is started again after it died begins with an empty folder too. On an agent (not a node) the folder has to exist, so `scratch` is for nodes.

### Another version of the node

Plan anew after you have changed a node's version in either direction. A node of 0.5.0 always stops the old container before it starts the new one. The control sees the version when it makes a plan, and says so there; it does not look again when the plan is applied.

### Updating the node itself

A node whose container Docker restarts by itself can replace itself, when the control asks it to. The design is in
[node-self-update.md](node-self-update.md). What an operator does:

- Run the node container with a restart policy and without `--rm`: `docker run -d --restart unless-stopped --name archaic-deploy-node ...` (the
  `docker run` of the unit below, without `--rm`, with `-d` and `--restart unless-stopped`). A node without one reports `update.off` and is left alone.
- The settings that are the node's own and that nothing the control sends changes: `--no-self-update` (never), `--self-update-repository`
  (the one repository on `--allow-registry` it may be replaced from; by default the repository of its own image), `--update-accept-secs` (120:
  the longest the pause lasts, from the control's go to the new node having the charge), `--update-take-secs` (60), `--update-calls-secs` (600: the longest the old node waits
  for the calls that run through it) and `--update-prove-secs` (600: how long the new node has to stay up before the old one ends). `--network`
  (`ARCHAIC_NODE_NETWORK`) names the service network, for several nodes on one machine.
- The state folder holds `charge.lock` (whoever holds it acts on the machine), `update.json` (the record, with the last result) and `format`.
  It must be on a file system where `flock` works between containers (a local one, not NFS).
- The old container is left stopped, not removed, until the next update removes it. It is the way back by hand: `docker start` it after stopping the new one.
- An image is made into a node only when it says that it can follow another node (labels `archaic-deploy.node.follows=1` and `archaic-deploy.node.version`, which `crates/node/Dockerfile` sets from `--build-arg NODE_VERSION=...`), and its version is the one the control named. An image from before self-updates is refused.

**A firewall script that the unit ran before the node** stays, as a unit of its own. A oneshot, `Before=docker.service` and `RequiredBy=docker.service`, with no `After=` or `Requires=` on Docker (a script that waits for Docker's chains would block the boot): the script makes the `DOCKER-USER` chain itself when it is missing and writes its rules by the network's subnet, not by an interface name, which Docker makes later. Check it with a real reboot on one machine first.

**Moving a node that a systemd unit starts** (once, by hand, with the node of 0.8.0 or any that cannot do this): stop and disable the
unit (`systemctl disable --now archaic-deploy-node`), start the node as above with the same arguments and the image by digest, and
remove the unit. The services keep running meanwhile, and the new start adopts them.

### systemd

```
[Unit]
Description=archaic-deploy node
Requires=docker.service
After=docker.service network-online.target
Wants=network-online.target

[Service]
# A container left by a crash that skipped --rm would make docker run fail.
ExecStartPre=-/usr/bin/docker rm -f archaic-deploy-node
ExecStart=/usr/bin/docker run --rm --name archaic-deploy-node --network host --pid host --gpus all \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v /var/lib/archaic-deploy-node:/var/lib/archaic-deploy-node \
  -v /etc/archaic-deploy-node:/etc/archaic-deploy-node:ro \
  -v /srv/models:/srv/models:ro \
  -v /srv/work:/srv/work \
  -v /etc/os-release:/host/os-release:ro \
  reg.test/archaic/deploy-node@sha256:<digest> run --allow-registry reg.test \
  --allow-mount-root /srv/models --allow-rw-root /srv/work \
  --registry-auth-file /etc/archaic-deploy-node/registry-auth
ExecStop=/usr/bin/docker stop archaic-deploy-node
Restart=on-failure
RestartSec=5
# Exit code 3: the control unpaired this node. Do not restart into a missing pairing.
RestartPreventExitStatus=3

[Install]
WantedBy=multi-user.target
```

`docker run` without `-d` exits with the node's exit code, so `RestartPreventExitStatus=3` sees it. A node run from the binary takes the same unit with `ExecStart=/usr/local/bin/archaic-deploy-node run ...` and no `ExecStop`.

## Models

A service can need a model whose files the control hands over. The node takes them with a folder for them:

```
archaic-deploy-node run ... --model-root /srv/weights --weights-reserve-gb 100
```

- Each model lies in `<model root>/sha256-<digest>/`, mounted read-only. Two services with the same model mount the same folder.
- `PUT /node/v1/weights/<digest>` with `{"files": [{"path", "size", "sha256"}]}` announces one and answers what is missing: `[{"path", "have"}]`, or `[]`. `PUT /node/v1/weights/<digest>/part?path=<path>&offset=<bytes>` brings the next bytes of a file, at most 64 MiB. 409 `go_on_at` says in `have` where the file goes on, for instance after a break. 408 `too_slow` ends a part of which nothing arrived for 30 seconds, or not all in ten minutes, as only one part is taken at a time; what arrived is kept.
- The last part of a file is answered when the file was read again and its sha256 is right; for a big file that takes a while. A wrong file is removed and begins anew. If that answer gets lost, announce the model again: `[]` says that all of it is there. If a file is announced with all its bytes and still as missing, an empty part at its end has it checked. The folder has its name only when every file is right.
- 507 `no_room` comes before the first byte, with the figures. `--weights-reserve-gb` stays free on the disk whatever is asked, `--weights-max-gb` limits all models together. If others fill the disk meanwhile, the model that is arriving is dropped.
- A plan with a deployment that mounts a model that is not whole here is refused as a whole; nothing is pulled, started or stopped.
- A model that no desired deployment mounts is removed 14 days after it was last wanted, or after one day when another needs the room, the oldest first. One that is wanted is never removed.

The folder must not lie inside another mount root or hold one. As a container the node needs it at the same path, writable: `-v /srv/weights:/srv/weights`. On the machine of the control the folder may be the control's own: what is there is not sent again, only looked at (each file and its size; a file changed later without changing its size is not noticed).

Models in pickle formats (`.pt`, `.bin`, `.pkl`) run code when they are loaded, inside the service's container.

## Closed services

What runs code that people write, or handles it, is `closed` in the catalogue. The entry says which of four it is and brings nothing else that could open it:

```yaml
services:
  myfunction:
    image: "registry.example/archaic/glue-reading-vote@sha256:..."
    gpu_memory_mib: 0
    closed: function
```

| `closed` | memory, no swap | processes | processors | way out | may bring |
|---|---|---|---|---|---|
| `function` | 2304 MiB | 256 | 1 | no | nothing |
| `image_function` | 4736 MiB | 256 | 2 | no | nothing: the image comes with the call |
| `builder` | 18944 MiB, 2048 of it for `/work` | 2048 | 4 | no | its key, a read-only file at `/run/secrets/receipt` |
| `publisher` | 512 MiB | 128 | 1 | yes | arguments, read-only files in `/run/secrets/` |

All have a read-only root, no capabilities, no new privileges, no card, and run as user 2000000000 plus their port, so no two on a machine are the same. A file they are to read must be readable for that user: keep it as 0444 in a folder only root can enter, below a read-only mount root. The builder's `/work` is in memory and goes with the container.

An entry for a glue function also says which one it is, and is called after it:

```yaml
  glue-reading-vote-0-2-0:
    image: "registry.example/archaic/glue-reading-vote@sha256:..."
    gpu_memory_mib: 0
    closed: function
    function: {name: reading_vote, version: 0.2.0, fingerprint: "sha256:...", inputs: {page: pool}, outputs: {page: pool}}
```

The catalogue never forgets a version of a function, also when it runs nowhere any more: an entry that is taken out would let somebody publish something else under its name.

The node has these numbers itself and checks every start. An image called `glue-...` without `closed`, or with that of another, does not start. An agent starts no closed service.

## What a node tells about its machine

`GET /node/v1/figures`, which only the paired control can ask, tells what is read every 10 s: the operating system, kernel, uptime, processor (model, cores, use), RAM, the disks of the mount roots, each NVIDIA card (name, use, memory, temperature), and for each running container of this fleet its name, published ports, start, RAM, processor (its use since the last reading, and `cpu_total`: the running totals of its processor time, `own`, and of the machine's, `machine`, in nanoseconds of one core) and card memory. `own` begins at nought when the container starts anew, while `machine` goes on: compare the start time too, as after a missed reading the new total can already be larger than the old one. What a container used between its last reading and its end is not told. What can't be read is `null`, never 0. `cards: []` means that the machine has no card.

Other containers of the machine are not told. A control whose recipes also use services on this machine that the fleet does not run can only show what they use with `--tell-all-containers`; it then learns the names, ports and use of every container there.

It is apart from the heartbeat, because a control of 0.3.1 or before refuses a heartbeat with a field it does not know.

## Unpair

```
archaic-deploy-node unpair          # forget the control; containers keep running
archaic-deploy-node unpair --stop   # stop this fleet's containers first
```

Unpair deletes `control.json`, the node's keys and certificates and `desired.json`. When the control unpairs the node over the tunnel, the node does the same without stopping anything and exits with code 3.

## Rotate

```
archaic-deploy-node rotate
```

```
next key sha256:6f0c...; the running node announces it to the control
```

### Node key

1. A next key is made in the state directory: `next.key` (mode 600, written to a temp file and renamed) and `next.crt`. Three things make one: `rotate`, the control's `POST /node/v1/rotate {"rotate_node": true}`, or a `node.key` older than 365 days (checked on every heartbeat).
2. On every heartbeat the node sends a `rotate` event with `node_next_fp`, until the control acknowledges that key.
3. The control acknowledges with `POST /node/v1/rotate {"node_next_fp": "<the announced fingerprint>"}`. A fingerprint that is not the node's pending next key gets 409 and changes nothing.
4. The node answers 204, drops the tunnel and dials on the next key.
5. When that dial succeeds, `next.*` replaces `node.*` and the old key is gone. If it fails, the node dials on its old key again and announces the next key again.
6. Whenever a dial on the current key fails while `next.key` is on disk, the next dial tries that key (only the node's own file: mode 600, same owner as `node.key`). So a node whose next key the control already promoted reconnects on it even if the node restarted or the 101 was lost before its own switch.

Key age is the modification time of `node.key`: copy a state directory with `cp -p` or the yearly rotation starts over.

### Control key

`POST /node/v1/rotate {"control_next_fp": "<fingerprint>"}` pins the control's next key beside the current one in `control.json`. The node accepts both until the first handshake in which the control presents the next key; from then on the next key is the only pin. There is no expiry on the node: until the control presents the next key, both stay pinned.

### What the control does

- On a `rotate` event, refuse a `node_next_fp` that is already pinned anywhere: another node's current or next key, this node's current key, or the control's own. Do not acknowledge a refused key, and record the refusal. The node keeps announcing it, which is harmless.
- The same node re-announcing the next key already stored for it (after a failed switch) is acknowledged again: storing it is idempotent.
- Otherwise store it as the node's next key with an expiry, accept connections on either key, then acknowledge.
- The first connection on the next key makes it the node's current key and drops the old one. Clear a next key that expires unused; the node then falls back to its old key and announces again.
- For a control rotation, send `control_next_fp` to every paired node and switch the listener to the new key only after each one acknowledged (204).
- The route answers 204, 409 (not the pending node key), 410 (unpaired) or 500 (the node could not write its state; nothing changed).
