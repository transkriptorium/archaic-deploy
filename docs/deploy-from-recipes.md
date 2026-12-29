# Deploy from recipes

`archaic-deploy` can derive `deployments.yaml` from what the recipes need, instead of you writing it. Three inputs go in: the recipes' requirements (read from `archaic-recipes requirements <recipe>`, never from the recipe files), a model catalogue, and a hosts file that says which machines and cards exist. Three commands work on them: `render`, `plan`, `apply`.

## The hosts file

```yaml
fleet: example            # names this fleet; every container it starts carries it as a label
live_recipes: [transcribe-pages]   # services of these recipes are always_on; all others are on_demand
hosts:
  gpu1:
    kind: agent           # or `local` (this machine). An agent host also needs url and key_env.
    url: "http://10.0.0.5:7070"
    key_env: ARCHAIC_DEPLOY_KEY_GPU1
    gpus:
      - {index: 0, total_mib: 49152}
    bind: 10.0.0.5        # private address only
    ports: {from: 8300, to: 8499}
    mount_roots: [/srv]
    model_root: /srv/weights   # optional: the node's --model-root; a service that runs a model is placed only where it is set
pins:                     # optional: fix a service to a host, card, replica or port
  - {service: layout, host: gpu1, gpu: 0, port: 8310}
policies:                 # optional: override the derived policy for a service (and model)
  - {service: pero, policy: always_on}
```

Examples: `examples/fleet-hosts.yaml` (one agent host) and `examples/fleet-local.yaml` (one local GPU).

## The catalogue

`catalogue/catalogue.yaml` ships with the tool. It has two maps.

- `vllm`: per model id, the `image` (pinned by digest), `default_max_model_len`, `fractions` (a list of `{min_card_mib, fraction}`; the entry with the largest `min_card_mib` not above the card size wins), optional `model_path` (weights mounted at a path: vLLM gets `--model <path> --served-model-name <model id>`), `max_num_seqs`, `limit_mm_per_prompt`, `env`, `mounts`, `extra_args` and `replicas`. The context length is the larger of the default and the largest context a recipe asks for.
- `services`: per service (`pero`, `layout`, `tatr`, `kraken`), the `image`, `gpu_memory_mib`, `replicas`, `mounts`, `env` and `args`.

A service entry may also say `model:` (what its image says of itself, as in `images/README.md`: `tasks`, `formats`, `path`, `args`, `env`, `files`). A recipe's requirements then may ask it for one exact model, besides `models` and `services`:

```json
{"recipe": "r", "service_models": {"words": {"service": "splitter", "model": "name@3", "digest": "sha256:..."}}}
```

`model` is the name with the exact version; `digest` names the files (`archaic_deploy_catalogue::Pinned`), which the node must hold whole (`archaic_deploy_catalogue::send`). The deployment is called `<service>-<name>-<version>-<replica>` (a name that is too long is cut, never the version, and a hash keeps long names apart), mounts `<model_root>/sha256-<hex>` read-only at the entry's `path`, and adds the entry's `args` and `env` with `{path}` filled in. Two needs with the same service, model and digest are one deployment; another version is another deployment; the same version with two digests is refused. A need for that model (`Need.model`) is met by that deployment alone; a need without a model by any.

The shipped `pero`, `layout`, `tatr` and `kraken` images are under `registry.example`, a placeholder: deriving refuses it until a layer sets the real `image` (same digest) of every service you use.

A service that is not among the shipped ones gets an entry under `services:` with a name of its own (small letters and digits, single dashes, at most 58 characters, not `vllm-...`), an image and `gpu_memory_mib`. It has to take calls on port 8000 and answer `GET /health` with 200, and with `{"ok": true}` when it answers in JSON, once it is ready. A recipe asks for it by that name:

```yaml
services:
  lines: {image: "registry.example/archaic/lines@sha256:...", gpu_memory_mib: 2500}
```

`--catalogue <file>` layers a file over the shipped catalogue; use it for your own models or mount paths. Repeat the flag to layer several files (for example a shared one, a private one and a host-local one): they merge in order, maps key by key and anything else (a `mounts` list, a value) replaced by the later file, so a later file may hold just the fields it sets. The result is validated once, so an empty `host_path` in one file is fine when a later file fills it, and is refused, naming the entry, when none does. Unknown keys are refused.

## Naming, placement, policy

- Names are `<service>-<slug>-<n>`: for vLLM the slug is the model id lowercased with other characters turned into `-`; for the other services it is omitted (`pero-0`). At most 63 characters.
- Placement is deterministic: pins first; then `always_on` is settled (a running one keeps its card while it still fits, the rest go best fit, to the card with the least room left that still fits, so whole cards stay free for big models); then `on_demand` (a running one keeps its card while it still fits, the rest go to the card with the most room, except a service asking no card memory, which goes best fit, so a CPU node takes it first). Ties go to the host name, then the GPU index. vLLM fractions on one card must sum to at most 1.0; other services count their fixed `gpu_memory_mib`. An `on_demand` deployment is accepted if it fits in what is left after every `always_on` one. If something does not fit, the command fails and says what and where.
- Policy: a service needed by a recipe in `live_recipes` is `always_on`; otherwise `on_demand` with a 30 minute idle stop. `policies` overrides it.
- The same inputs always give the same output, byte for byte.

## Commands

All three take `--recipes <r>...`, `--hosts <file>`, optional `--catalogue <file>` (repeatable) and `--engine <path>` (default `archaic-recipes`, or `ARCHAIC_RECIPES_BIN`).

- `render` prints the derived `deployments.yaml` to stdout. It touches nothing. Without `--live` it asks no machine either, so a service that is there already may have another port or card than the file says; the file's first lines say so. `render --live` reads what is there first. Use that for the file of a server.
- `plan` reads what runs on each host and prints the difference: `create`, `keep`, `update`, `move`, `adopt`, `delete`, one line per card with the memory in use, warnings, and foreign containers it saw. Exit 0 means nothing to do, 3 means changes are pending, 4 that a recipe is refused (also when changes are pending: 4 wins over 3), 1 is an error. A recipe whose model or service the catalogue lacks is refused: it stands at the top with the reason, the plan is for the others, and what the refused one needs stays exactly as it runs, also when others need it. A change that they want there waits. Nothing is deleted until the recipe or the catalogue is repaired or the recipe is left out. `--json` prints the plan as JSON; `--out <file>` saves it. It warns when memory on a card is used by processes that are not this fleet's.
- `apply` makes the hosts match. Exit 0 only when everything was done; 4 when something was refused, skipped or waits, or when something that is kept is not ready, and the last line says which and what lets it go on; 1 when anything failed. `--plan <file>` applies a saved plan and refuses if the derived or live state has changed since. `--wait-secs N` bounds the wait for readiness. What did not get ready in that time keeps running and keeps its memory; the output says how to stop it.

## Safety rules

- `apply` stops or replaces only containers that carry this fleet's `archaic-deploy.fleet` label, and only the exact container the plan recorded. Anything else is reported as foreign and left alone. A container of a planned name that is not this fleet's stops the apply.
- A move to another card or host, and the one-time adoption of a pre-existing container (it is recreated with labels, a brief outage), happen only with `--allow-moves`. A move across hosts starts the new container first, then stops the old one.
- A move's source is stopped once its target is ready. Nothing is deleted before everything that stays runs and answers, as nobody knows what takes over from it: what this apply started and also what an earlier one did. Nothing either when something was skipped, as that may be the successor. So a second `apply` after one that gave up waits again. A service that stays and will never answer holds this up: repair it, take it out of the recipes, or name it with `--proceed-without <name>`. To stop it by hand is no way past: the next plan creates it again and waits for it. An `on_demand` service that sleeps or crashed holds nothing up, except the container of its own name that it is to take over from.
- A plan compares what is wanted, not whether it works: a kept service whose container exited stays "keep", with a warning. `apply` starts it again once, before it waits for anything, if its card has room; its old log goes with the old container, so read that first (`docker logs archaic-deploy-<name>`) if you want to know why it died. This needs no lease counts and holds nothing up but deletions. An `on_demand` one is started only when it is to take over from one of its name elsewhere; what a server or a node looks after is left to it.
- A change (another image, model or setting) starts beside the old container, on a port of its own, and the old one stops when the new one is ready. So the port of a service changes with its content; pin it in the hosts file if something calls it at a fixed address, and then each change stops the old one first. If the new one does not get ready, the old one goes on, and the next `apply` goes on waiting for the new one. Until then the new one keeps its memory on the card, so that you can look at its log; the end of `apply` says which it is and how to remove it. The container's name ends in eight digits of its content, `archaic-deploy-<name>-<digits>`; the deployment's name does not change.
- Both cannot run at the same time when the card has no room for two, when the hosts file pins the port or no other port of the range is free, when both would write to the same folder, or when its node is of version 0.5.0 or before. The plan says which, and the item is skipped until you say `--stop-first <name>`: then the old one stops first, and the service is down until the new one is ready. If that never happens, the old one does not come back by itself. You can give `--stop-first` for any change, also when the plan sees no reason. Folders that hold nothing of value can be marked `scratch: true` (see [node.md](node.md)); then each container has its own.
- A service whose container has the same content keeps that one's port as long as it stays on the machine and in the range. A new name gets the lowest port that no other container still has, because both run side by side until the new one is ready; when there is none, the plan fails and says so. A change in a full range takes the port of the container it replaces, which then has to stop first. A port that the hosts file pins stays pinned: if a service of another name has it, the new one can't start and nothing is stopped. Then remove the old one by hand first (`docker rm -f` on its host, with its name from `docker ps`) and apply again, with the work standing still in between, or pin another port.
- A deployment with active leases is not touched; the plan says so. `--force-leases` overrides this. With `--server`, lease counts come from the server; if they cannot be read, `apply` refuses everything except creating new deployments.
- Images are never pulled: pull them on each host first. Before `apply` stops an old container it asks whether the image of the new one is there (an agent of 0.5.0 cannot be asked). Nothing running is stopped to make room.
- Containers that are already right (same spec hash) are kept.

## `--server`

With `--server`, `plan` and `apply` read lease counts from a running `archaic-deploy-server` (`GET /v1/deployments`), and nothing else. `apply` always acts on the hosts directly, and a running server would not know it, so `apply` refuses every update, move, adoption or delete of a deployment that the server manages. To change those: plan with `--server` to see the leases, drain them, stop the server, run `apply --force-leases`, then start the server on the file from `render --live`. Creates of new deployments are not affected. Lease counts reflect only that server's own manager: leases held through another manager are invisible. A server endpoint that applies the file itself is the proper follow-up; until then, stop the server first. Before stopping old containers (after a move, or a delete) `apply` reads the lease counts again and skips any stop whose deployment gained a lease.

`on_demand` deployments that do not exist yet are not started by `apply`; they are listed as "left to start on demand" and start when a `need` asks for them (so `plan` keeps showing them as creates). An `on_demand` deployment that replaces a running container is started again.

## One machine, one GPU

```
archaic-deploy render --recipes pages-ocr.yaml --hosts local.yaml > deployments.yaml
archaic-deploy up
```

`local.yaml` is a hosts file with one `local` host, like `examples/fleet-local.yaml`. `up` reads `deployments.yaml` and starts the `always_on` services; list the recipe under `live_recipes` so its services are `always_on`.

## Outside this repository

The hosts file and catalogue overlay of a real fleet belong in your own configuration repository, not here.
