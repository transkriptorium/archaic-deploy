# Changelog

## Unreleased

### On-demand services are put where they fit together

- A service that runs on demand is put on a card where it fits beside the largest other on-demand service of that card (so that both can be awake), when there is such a card; where there is none it is placed as before, on the card with the most room, and the budget reports each as fitting alone.

### Our facts of models by a pattern of names

- **`name` of an entry of our facts may hold `*`** (any letters, also none; the whole name has to match; nothing else is special): `{source: mlflow, name: "*-lines-htr", format: torch}`. A model that somebody registers next week in such a family needs no new line. The entry with the exact name goes before one with a pattern, fact by fact; a tag in the registry goes before both. Lists written before read as before.

### A service with a model of a source is ready

- **A service that was handed `mlflow:name@3` (or `huggingface:`, `folder:`) is not asked to report that id.** It reports its own name for the files (`geom_Mlp-v3.ckpt`), as no service can know the id that a catalogue gives its model, and the deployment stayed "starting" until the apply took it away again. The id of a source is no longer compared with what `/health` says; one without a source (`lines-mlp@3`) is held to it as before.

### A model that MLflow 3 registered from a logged model

- **A version whose `source` is the path of its logged model is read as that model.** MLflow 3 gives a version that was registered from a logged model the address of its files, `<store>/<experiment>/models/m-<id>/artifacts`, and not `models:/m-<id>`; every such version was refused ("its files are neither in its run nor in a logged model"). The id is taken from the path; where the files lie is asked of MLflow and has to be one of ours (`stores`), as for every other logged model. Nothing is called at the address.
- **An empty file has no size in MLflow's list** (it leaves out a zero, as proto3 does), and every logged model of the pyfunc kind has one (`code/<package>/__init__.py`): the whole model was refused with "MLflow does not say its size". A file with no size is now one of 0 bytes; a size that is no number is still refused.
- The refusal now says what the address looks like (`its source is `s3:/<name>/<number>/models/m-<id>/artifacts``), with no name or number of it, so that whoever reads it can tell which form MLflow gave.

### Adding a model's deployment without a plan

- **`place_model(wanted, fleet, told, live, answering, most)`** gives the step and the deployment for one more service that runs a model, as `Publication::place` does for a published function: it only adds, and says nothing of the other services. For a service that needs no card (`gpu_memory_mib` 0), on a node that keeps models (`model_root`), answers, takes new things, has a free port and fewer than `most` deployments of models. Otherwise the error says why for each machine; a service that needs a card is left to an administrator's plan. `Told::on` and `Told::models_on` list what a machine was told. A need that names no model is never met by a service deployment that runs a model (`need::matches`), so a step that asks for the service as it is does not reach the deployment that another step chose a model for; a need that names a model is met by that one alone. A deployment that is made again from what it was told, with no entry of the catalogue, keeps its model (`ServiceSettings.model`), so that a plan over what runs does not change it.

### Services that run one exact model

- **A service of its own can be deployed with one exact model.** A catalogue entry may carry `model:` (what the image says: tasks, formats, `path`, `args`, `env`, and now `files`). `RecipeReqs` has `service_models` (service, `name@version`, digest of the files), and the hosts file has `model_root` per host. `derive` makes one deployment for each service, model and digest, called `<service>-<slug>-<replica>`; placement mounts `<model_root>/sha256-<hex>` read-only at the entry's path and fills `{path}` in `args` and `env`. A machine without `model_root` gets none (`PlaceError::NoModelRoot`). `need::matches` lets a need with a model be met by a service deployment that runs exactly that model, where it said "serves no model". All new fields are optional: files written before read as before, and a deployment written now has the same shape as one that was always possible (`ServiceSettings.model`, a mount).
- **`ServesModels.files`**: which of a model's files a service takes (`*.ckpt`, `config.yaml`; one `*` per name, never across `/`). `select_files` picks them from a source's listing, so that code, a pickled program and environment files of a logged model are not sent. Without it, all of a model's files, as before.
- **Names.** A service that runs a model is called `<service>-<name>-<version>-<replica>`. When that is over 63 characters the name is cut and the version never is; six digits of a hash over service, whole name and version keep two long names with one beginning apart. The names of vLLM's deployments are exactly what they were.
- **A refused recipe keeps its models in place.** `Refused.service_models` (service and `name@version`) is known to `Refused::needs` like `models`, so what runs for a refused recipe is left alone. A value written before has none.
- **Files of a logged model.** A label may say `"files": ["*.ckpt", "config.yaml", "artifacts/*.ckpt", "artifacts/config.yaml"]`, since MLflow's logged models hold the weights under `artifacts/` beside code, an environment and a pickled program. `take_files` gives what is sent, and says "this model holds none of the files that <service> takes" before anything is sent when there are none. When the paths of a model's files are known (`ModelFacts.files`, up to 500 of them, read by the MLflow source), `fits` gives a new reason, `Misfits::Files`, to a model that holds none of what the service takes; a model whose files are not listed is not refused for it.
- Breaking for programs that build the values themselves: `RecipeReqs`, `Refused` and `Wanted` have a new field, `ServiceEntry` has `model`, `ModelFacts` has `files`, `PlaceError` has `NoModelRoot`, `Misfits` has `Files`, `DeriveError` has three new cases.

### Models

- **A bare `architecture` or `task` tag counts**, behind `archaic.architecture` and `archaic.task`, in any case of the key. Models were tagged that way before the prefix was. Of all other facts only the prefixed tag is read, as before. The prefixed tag, on the version or on the model, wins over the bare one.
- **What a model says is compared without regard to case** when a service is asked whether it fits (`GATv2` and `gatv2` are one architecture).
- **A model can be sent to a node by whoever holds its source** (`archaic_deploy_catalogue::send`). `Pinned::read` reads the files that a service takes once, for their sums and the digest, and the result is kept: a version does not change. `send` announces the model to a node, sends only what is missing from where each file stopped, in parts of 8 MiB, and takes a file up again at the byte the node names. Bytes that differ from the kept sums are refused with `SendError::Changed` before the last part of the file goes, and the node checks every file against its sum too. The account of the source stays with the sender; the node and its services never have one. The node's side is as it was (`--model-root`); the way to it is a small trait, `NodeWeights`, which the control's side of the tunnel implements.

## 0.8.0

Starts and stops go through to their end, and a node says how much processor time each container took. **Update the control first, then the nodes**; older controls and nodes work with this version in both directions.

### Node

- **A node can forget a service that has no container.** Until now it kept every service, and its port, until a plan stopped its container; one that rested or never got a container stayed for good. `DELETE /node/v1/deployments/{name}`, over the tunnel as every call to a node, forgets it. It never touches a container: when there is one, in any state, it is refused. Older controls and nodes work on with this version, in both directions.
- **The start and the stop of a service go through to their end, also when the control hangs up.** A stop that broke off could leave a service that ran on and was taken for stopped, so that the node didn't start it again after a crash; a start could leave a container that never ran. Who asks while one goes on gets 409 `applying`, as during a plan.
- New in `GET /node/v1/figures`: `cpu_total`, the running total of processor time of each container, with the machine's beside it. The heartbeat is as it was. Older controls and nodes work on with this version, in both directions: an older control doesn't read the field, and of an older node it is `null`.

## 0.7.0

A changed service no longer has a gap. **Update the control first, then the nodes**, as always; from 0.6.0 on each order works, but only both together do what is new.

### Node

- **Calls change over before the old container stops.** Until now a service that was in use was changed only with `force_leases`, and then there was a gap of 0.6 to 2.6 seconds. Now the new container gets the calls when it is ready, and the old one ends those it has, for `--drain-secs` (600) at most. docs/node.md, "A change without a gap", has the rest.
- **No `force_leases` for that any more.** What counts are the calls that the old container still has, and not whether somebody holds a lease.
- A change there and back does not start the first one again while it still ends its calls: it takes over again.
- New in the heartbeat: `draining`, the old containers with the calls they still have. Only a control that says its version gets it, as an older one refuses a field that it does not know. The control says it from this version on, in every request.
- **Repaired: a disk that stood still broke the node's tunnel.** The node flushed its files to disk on the threads that also serve the tunnel. When a flush took longer than some ten seconds, as on a disk that is being cleared or is full, calls were not answered, and after about 20 seconds without an answer to its pings the tunnel was closed: every call on that node failed until it had connected again. 0.6.0 to 0.6.2 have this fault. Now those flushes have threads of their own.
- **Repaired: no call waits for a container that Docker holds.** At every call the node inspected each container on the machine, also those of others. Docker holds a container while it starts or removes it, and the inspect waits so long: as a rule a moment, on a slow disk half a minute, and then every call on that node was lost. It took no change of the service that was called. 0.6.0 to 0.6.2 have this fault. Now a call asks only for Docker's list of what runs for this fleet, which waits for no container. When Docker gives no list within ten seconds, the caller hears that Docker on this machine doesn't answer.
- **An old container that Docker does not stop runs on**, and is tried again after 5 seconds, then after longer pauses up to a minute. The node's log says so, and what a person can do. Until it is gone its content can come back into use, and no plan waits longer than three minutes for a stop.
- Calls go only to the very container that was found ready. Until now one with our labels on the same port could get them, also when nobody knew its content.
- A paused container gets no calls: the answer is "not ready" at once. Until now they went to it and got none.
- The end of a tunnel says which side ended it and why, in the node's log and in the error of a call. It said "connection error".
- A node whose key the control does not take says in its log that it may have been unpaired, and what to do. It said only "connection error".
- For that short time two containers of a service hold memory. A plan that is made meanwhile sees it as memory in use.

### Command line

- **An `apply` exits 4, too, when something that it keeps is not ready**, and the last line names it. That was a 0, and a script did not see it. Whoever names the service with `--proceed-without` gets the 0.
- To bring a dead container back counts as something done in the last line.
- An error in a catalogue, a hosts file, a deployments file or our facts of models no longer says the value that it found: a key in the wrong place is not to be on a screen or in a log.

### Models

- **Files in MLflow are asked for only in our own stores.** Such a question makes MLflow connect to the place that stands in the run or logged model, whoever wrote it there, and an older MLflow does not check which. A model whose files lie in a bucket needs that bucket in the settings now (`MlflowCfg::stores`), or its size is not known and it cannot be fetched.

### API

- `ApplyOpts` has `handover` (`None`: as before), with the trait `Handover`; `Manager::take_over`; `without_value`; `Heartbeat` has `draining`, and `RunCfg` has `drain`. `ContainerRuntime` has `running(fleet)`, with a default that asks `list_managed`. A dead container that is brought back has a step `Started`.

## 0.6.2

Whether a model may be hosted for money. Nothing else has changed, and nothing on a node.

- **A yes no longer hides a no.** A tag `archaic.commercial: yes` won over a licence that forbids it, and over a `commercial: no` in our own list of facts. Now a no wins over a yes, except over a yes of our own list, which wins over tags and cards in both directions, for the licence too. For all other facts a tag wins over the list, as before.
- **A yes of the list over a licence that forbids it needs a `reason`** beside it, such as a contract. An entry of today without one gives `contradiction` from now on.
- **New answer `contradiction`** (`Commercial::Contradiction`): somebody says yes and the licence says no. It counts as not known. Whoever compares with `no` alone has to compare with `yes`.
- `non-commercial` and `non commercial` in a licence's name forbid it too, as `noncommercial` and `NC` did. `true`, `false` and capitals are understood in `commercial`.
- `ModelFacts` has `reason`, and `overruled`: the licence that forbade it before our list named another one. Each fact says who says it (`from`), as before.

## 0.6.1

From 0.6.0 the control and the nodes can be updated in any order. From 0.5.0 it is as 0.6.0 says below: the control first, and the way back too, only that no dead container has to be removed by hand any more.

- **Repaired: after a way back to 0.5.0 and forth again an apply could fail with 422** until somebody removed a dead container by hand. A crash on the older node leaves two containers of one content, one dead and one that runs, and the node refused to delete the dead one, as it looked like the deployment's own. It now goes with the next plan. That holds for a container that does not run, has the same content and one of the two names that only this program gives, while its twin runs. Everything else of that content is refused as before.
- **One recipe that the catalogue cannot serve no longer stops the plan for all others.** A model or service that is missing there used to be an error for everything. Now that recipe is refused with its reason, at the top of what `plan` and `apply` say and in the plan's JSON (`refused`), and the others get what they need. What the refused one needs and what runs stays exactly as it runs, also when others need it too, and is named (`left_alone`). A change that others want there stands under `waiting` with the reason, and how much context the refused one needs, and that it is live, still counts. Nothing is deleted while a recipe is refused, as what it needs may be what replaces it: the plan still names what it would delete and why that stays, and `waiting` names a new service that needs the memory or the port of it, which is then not tried. The last line of `apply` says whether anything was done, what is refused, and with which flag the rest can go on; where no flag helps, that to apply again changes nothing. `render` writes no file then, as before.
- **A new exit code: 4** means "done, but something was refused, skipped or waits", from `apply`, and from `plan` when a recipe is refused. Until now that was a 1, as for a failure. A script that asks for 1 when something was skipped (`--stop-first`, `--allow-moves`, calls that still run) has to ask for 4 now; 1 is only for what failed.
- **A published function stays in every plan**, whether a recipe needs it or not. A missing entry in the catalogue does not take it away either: it stays as it runs, and the plan says at its top that the entry is missing (`without_entry`).
- A heartbeat's containers, statuses and plan are of one moment. Right after a start it could say "ready" and not list the container yet, and a plan made from it said "create" for what ran.
- API: `Plan` has `refused`, `waiting`, `without_entry`, `Plan::refuse` and `Plan::without_entry`; `Skip` has `Refused`, which no node sends; `Refused`, `derive_each`, `derive_placed_each`, `functions_told`, `Catalogue::function`. `derive` and `derive_placed` are as before.

## 0.6.0

**Read this before you update to 0.6.0**

- **A change that interrupts a service no longer happens in silence.** Until now each change stopped the old container first, and the service was down until the new one was ready. Now the new one starts beside it. Where that cannot be, `apply` leaves the service as it is, says why, and exits 1 until you confirm it by name:

  `archaic-deploy apply --recipes <r>... --hosts <file> --stop-first <name>`

  Before you confirm: an apply from the command line never pulls. The image must be on the machine (`docker pull`), and `apply` says so before it stops anything; only an agent of 0.5.0 cannot be asked. A script that applies without anybody looking needs this flag for such services. Those are all with a pinned port, with a card that has no room for two, or with a writable folder. **`pero` of the shipped catalogue is one of them**, as it mounts its folder writable, for the temporary files of `/page`. If you call only `/page/v2`, set `read_only: true` on that mount. If you call `/page` on a node, mount `/data` read-only, with an empty folder `bne` in it, and a folder with `scratch: true` at `/data/bne`.
- **A change gives the service another port of its range**: 8301 after 8300, and back with the next one. Whoever reaches services through the control, the server or `need` notices nothing. Whoever calls one at a fixed address has to pin its port in the hosts file, and then each change of it needs `--stop-first`.
- **Update the control first, then the nodes.** The control of nodes is archaic-gateway, and the new one is the first version whose changelog says that it uses archaic-deploy 0.6.0. A control of 0.5.0 cannot read the heartbeat of a node that runs a service by name. A node of 0.5.0 beside a new control stops the old container first, whatever the plan says. The new gateway sees that it is an old one, so its plan says so and wants the confirmation. That is seen when the plan is made: a node put back to 0.5.0 between plan and apply stops the old one first without a word, so plan anew after any change of a node's version.
- **The way back.** One service by name in a node's `desired.json` makes 0.5.0 drop the whole file ("starting with nothing desired"): the containers run on, but nobody restarts any of them after a crash, not `pero` either. A control of 0.5.0 does the same with the set it has stored. A mount with `scratch: true` and a `closed` service do it too. So first take all three out of recipes and catalogue: the services by name, every `scratch: true` (also the one for `pero` above) and the closed services. Apply that to every node (for a service that loses its `scratch: true` that is an interrupting change and needs `--stop-first`), and only then go back, the nodes first and the control last. When a container crashes after that, 0.5.0 starts it again under its plain name, without the digits. Remove the dead one with `docker rm` before the next apply, which fails otherwise: nothing that runs is stopped, but nothing is changed either.

### apply

- **A change runs beside the old one.** A new image, model or setting used to stop the old container first. Now the new one starts beside it, on a port of its own, and the old one stops when the new one is ready. If the new one does not get ready, the old one goes on.
- A container's name ends in eight digits of what runs in it: `archaic-deploy-<name>-<digits>`. The name of the deployment stays as it is, and so do its hash and every container that runs now: none is replaced by the update. The same content has the same digits.
- When both cannot run at the same time, the plan says why: no room on the card (with how much is missing), a port that both would need, or a folder that both would write to. **Then nothing is stopped without `--stop-first <name>`**, which says that the service may be down until the new one is ready. The flag is taken for any change, also when the plan sees no reason.
- Before the first container stops, `apply` asks whether the machine takes the new one, and whether the card would have the room without the old one. The second is known only where the agent or node sees which container holds the memory.
- On a node, an old container goes on doing the work, and is looked after, until the new one has taken over. A new one that did not get ready keeps its memory; the end of the apply names it, with the command that removes it.
- A node that dies in the middle of a change with `--stop-first` goes on with the new container when it is started again, and never runs two that have one port or write to one folder.
- Repaired: a kept service on a node was stopped when only its policy changed.
- Repaired: a second container that is dead no longer hides the one that runs.
- New: `scratch: true` on a writable mount whose content is worth nothing afterwards. Each container gets an empty folder of its own in it, called by its digits, and it goes with the container. So two of them can run side by side. A node of 0.5.0 refuses it.
- Nodes and agents say their version in every answer, in the header `archaic-deploy-version`.
- API: `PlanItem` has `interrupts`, `ApplyOpts` has `stop_first`, `Skip` has `WouldInterrupt`; `hash_of`, `own_container`, `deployment_in`; `Plan::on_old_nodes` and `Plan::stop_first`; `ContainerRuntime::takes`, and `POST /v1/takes` on an agent; `GpuHolder` has `container`.

### Services by name

- New: a service needs no release of this program any more. `ServiceKind::Named(ServiceName)` is any service by its name, small letters and digits with single dashes between them; the catalogue says what it is, as for `pero` or `layout`: image, memory, mounts. Recipes, pins and policies name it so. In files and on the wire each service is its plain name, as before.
- A pin or policy with a name that the catalogue does not have is refused when the plan is made, as a slip of the pen would otherwise only show in where things run. Until now an unknown word was refused when the file was read.
- `ServiceKind` is no longer `Copy`, has `as_str`, `Display` and `FromStr`, and `deployment_name` takes it by reference. **Update the control first:** one of 0.5.0 cannot read the heartbeat of a node that runs a named service.
- An unknown service in a recipe or hosts file is answered with the nearest known name. In a deployments file any name is a service now, so `check`, `up` and the server warn about one that is close to a known name, as `perro` is to `pero`.

### Closed services

- A service or deployment called `glue-...` runs only `closed`, whatever its image is called.
- New: a service can be `closed`, for what runs or handles code that people write: `function`, `image_function`, `builder` or `publisher`. Its container has a read-only root, no capabilities, no new privileges, no card, a user of its own, and limits on memory, processes and processors; only the publisher has a way out. The plan says which of the four, and the numbers belong to the machine that starts it. An image called `glue-...` starts only closed, and closed services start only on a node.
- A node creates a second network, `archaic-deploy-node-closed`, when the first such service starts. `docs/node.md` has the firewall rule for it.
- API: `ContainerSpec`, `ServiceSettings` and `ServiceEntry` have a field `closed`, `ManagedContainer` has `address`. Every other service keeps its spec hash, so none is replaced.
- New: glue functions as services. A catalogue entry can say which function it is (`function`: name, version, fingerprint, ports, params); it stands under the function's own name, `glue-reading-vote-0-2-0`, and is closed as it must be. `glue_entry` makes the whole entry from the function and the image's digest. `Publication::place` gives the one new deployment of a published function, on the first machine of the settings that has room (16 functions with 36864 MiB unless they say otherwise), at a port nobody has, and says nothing of any other service. It passes over a machine that is full, silent or older than 0.6.0. `Addition::join` then gives that one machine's whole new set, counted again against the record of that moment (`Told`, which has every machine or is refused). Nothing calls them yet.
- A catalogue never forgets a version of a function: an entry that is taken out would let somebody publish something else under its name.
- The builder has 18944 MiB: four compilers of 4 GiB, its folder of 2 GiB, and a replay that brings the images of its pages. The images of archaic-recipes 0.16.0 start only with this version or a newer one.
- No function has a way out of its network: images come with the call (archaic-recipes 0.16.0). `image_function` differs from `function` in memory and processors only, and takes no variables.

### Models

- New: `HuggingFace`, a source for models of the Hub that the settings name by their commit. `Said` has the variant `Files`.
- Of a model of the Hub only the files that its format needs are handed over. `ModelFacts` says whether they are pickle files (`pickle`), whether the model brings code of its own (`own_code`), which comes along only when the settings say so for that model, and whether its authors ask for something first (`gated`). `None` is "nobody looked".
- Our own list of facts now wins over a model's card. A tag in the registry still wins over the list, and so does the format that the files show.
- `Problem` says its `kind`: `gone` only when the source said clearly that it is not there, or when it was read whole and can't be used; `unread` for everything else, such as no answer, a refusal, a list that was cut or a page of something in between; `note` for a remark. A registry with other words than `MANIFEST_UNKNOWN` and `NAME_UNKNOWN` never says `gone`. Whoever keeps the last reading lets an entry go only when it is `gone`, or when `Registry::have` or `ModelSource::resolve` says so for exactly that name.
- `ModelVersion::whole` is false when its size or measures could not be read just now. An empty model folder is an error: a disk that is not mounted looks the same. `SourceError` has `Unsure`.
- Fixed: `Registry::read` could not be run in a spawned task (its future was not `Send` for the compiler), so no program could read in the background.

### Node

- A node accepts a deployment at once while it removes another model: the lock between the two is held only for the renaming.
- What is left of a model when the node stopped while removing it counts for `--weights-max-gb`, and goes when the model is announced again.

## 0.5.0

**For who raises the version:** `NodeApply` and `ApplyOpts` have the new field `proceed_without`, `ApplyOpts` also `looked_after`, `RunCfg` also `weights`; `place_checked` takes what is on the machines now. Update the control first, then its nodes.

- **No line of a container's log is in a reason any more.** `last_failure`, the output of `apply` and `up` and what a node tells its control carried the last twenty lines, and with them whatever a service had written there, a password too. Now the reason names the `docker logs` command. `logs` still shows them to who asks. Records made before keep what they hold.

- `apply` leaves what still loads when its wait ends, and names it, as documented. A second clock could end the wait first, most of all when several containers started one after the other, and then stopped them.
- New: a service's image can say what it is, in one label, `archaic-deploy.service` (`ServiceDescription`, `describe_labels`): name and version, ports, health address, memory with and without a card, which models it serves and how it is told which one, its settings. Nothing deploys by it yet.
- New crate `archaic-deploy-catalogue`: `Registry::read` lists the images of the repositories named in its settings with tags, digest, age, size and what each says about itself. It reads only, with an account that may pull. No new outside package.

### Models

- New: models behind one interface, `ModelSource` (list, resolve a version or an alias, files, read from an offset), for MLflow and for a folder with `SHA256SUMS`. `fits` says whether a service can serve a model and names each reason; a fact that nobody states is a reason. `digest_of` pins a model by all its files. `OurFacts` adds facts from a file of ours where the model has no tag.

### Node

- New: a node takes models from its control, through the tunnel (`archaic-deploy-node run --model-root <folder>`, with `--weights-reserve-gb`, 100 by default, and `--weights-max-gb`). They arrive in parts of at most 64 MiB, go on after a break, and are checked file by file; a service that mounts one is refused until all of it is there. What nobody wants is removed after 14 days. `GET /node/v1/weights` tells what is there. Without the flag a node is as before, and answers 404 `no_model_root`. See [docs/node.md](docs/node.md).
- New: `archaic_deploy_catalogue::Store`, the folder of models by digest, for a node and for a control; both may use one folder.
- `RunCfg` has the new public field `weights`, so code that builds it field by field needs it.

### apply

- **A second `apply` no longer stops the old service before its successor is ready.** After an apply that gave up waiting, the next one took the containers that were still loading for unchanged, waited for nothing, stopped what they replace and ended with 0. Now everything that stays must run and answer before anything is deleted, on a node too; a move's source goes when its own target runs and answers. An apply that stops nothing doesn't wait for what it keeps. Nothing is deleted either when something was skipped (`--allow-moves`, leases), as that may be the successor. `--proceed-without <name>` goes past one that is kept or was skipped; the output names it. An apply without changes says what does not answer. A dead on-demand service holds up only the container of its own name. While a node waits before a stop, crashes are repaired and services can be woken. `ApplyOpts` and `NodeApply` have the new field `proceed_without`; a node of before is only sent it when it is used.
- `archaic-deploy apply` says how to stop a container that did not get ready: it keeps its card's memory.
- **A replacement under a new name goes through in one apply.** It got the port of the service it replaces, and Docker can't start a container on a port that another one still has. A new name now gets a port that no other container of this fleet has, and a service whose container is there keeps its port, whatever else changes. A port that is pinned stays pinned. When the range is full the plan says so.
- A kept service whose container does not run is started again, once and without lease counts, if its card has room; when that is not possible the last line says why. The plan says "keep" as before, with a warning.
- `render --live` asks the machines first, so that the file names the ports and cards in use. Without it the file's first lines say that nobody looked.
- A host tells the port of a container that does not run, too.
- A node stops a move's source without waiting for a deletion in the same phase, ends its wait at once when somebody stops what it waits for, and pauses between its looks. A move's target gets some tries before its source is left running.
- API: `place_beside` is `place` with what is on the machines now, and `place_checked` takes that too. `ApplyOpts` has `looked_after`.

### Registry

- `Registry::read` gives a `Reading`, `Whole` or `Partly`, and an error when it could read nothing, so that whoever keeps the last reading cannot overlook it. `latest` is always among the tags that are read, and signatures (`sha256-....sig`) are not taken for images.

## 0.4.0

- New: `GET /node/v1/figures` on a node: what the machine and this fleet's containers use, read every 10 s. The heartbeat is as before, so nodes and controls of either version work together. `archaic-deploy-node run --tell-all-containers` tells the machine's other containers too.
- New: `archaic_deploy_agent::Sampler`, the same for a program that wants to know its own machine.
- `RunCfg` has the new public fields `containers` and `tell_all_containers`, so code that builds it field by field needs them.

## 0.3.1

- **A running manager no longer undoes what someone else did to its containers.** A container that was gone was started again from the declaration read at start, so `archaic-deploy stop` was undone, and a container replaced with a new spec was replaced by the old one. Now a container that runs is adopted, one that was removed was stopped by someone, and the file is read again before a start (`Manager::set_source`; the server sets it). Nodes are unchanged: their control says what runs.
- **Only its own containers are stopped or replaced without being asked**: those with the label `archaic-deploy.started-by` and its name (`Manager::set_owner`; the server sets it). Any other is served when it answers, and else left running with the reason in `last_failure`. This is new for the idle timer, a hang and a mismatch. Containers from before this version count as someone else's until they are started anew.
- `start` fails when the declaration in the file can't be used. A restart after a crash uses the last good one and says so in `last_failure`.
- `Status.held`: stopped by someone, not by the idle timer. No call starts it, also when it is `on_demand` (before, the next call did). `stop` works from every state. `Manager::{set_held, held}` carry it over a restart; when it is not known what was stopped, nothing is started.
- `Status.ours`: false for a container this program did not start.
- `Manager::wake` starts a deployment for a call. `build_manager_with` builds a manager for a process that stays.
- `archaic-deploy-agent --version`.

## 0.3.0

- `archaic-deploy-fleet`, the protocol between a control and its nodes: an Ed25519 key per side (fingerprint `sha256:` of the SubjectPublicKeyInfo), the one-time pairing bundle, pinned-key TLS 1.3 with no CA and no resumption, one listener that tells pairing from node connections by ALPN, and the tunnel the node dials (an HTTP/1.1 upgrade to HTTP/2 with the roles reversed) with its wire bodies.
- `archaic-deploy-node`, a daemon that runs a host's deployments for a remote control. It pairs once with a bundle, dials out and keeps one tunnel up, heartbeats hardware, disks and statuses every 5 s, and applies the control's plans in two phases from its own live state. Its policy runs on every container start: one registry with digest-pinned images, loopback publish on exactly `127.0.0.1`, mounts in read-only roots or node-made per-deployment writable directories, its own bridge network without inter-container traffic, and only its own fleet's containers stopped. `/svc/<deployment>/...` reaches a ready deployment's loopback port. `unpair` (also from the control, exit code 3) and `unpair --stop`. See [docs/node.md](docs/node.md).
- Key rotation both ways: `archaic-deploy-node rotate`, the control's `POST /node/v1/rotate {rotate_node}` or a key older than 365 days makes a next key that the node announces (`rotate` event) and switches to after the control acknowledges it and a reconnect on it succeeds; `{control_next_fp}` pins the control's next key until the node meets it. A failed switch leaves the old key working.
- Node image `crates/node/Dockerfile` (about 16 MB on distroless).
- `apply` and placement derivation moved into `archaic-deploy-core`, so the CLI, the node and a control call the same code; apply steps stream with typed outcomes. Hosts may be `node` (`cpu_only`, `draining`); `cpu_only` stays out of existing spec hashes.
- Placement of `always_on` is best fit: an unpinned `always_on` deployment goes to the card with the least room left that still fits it (was: first fit), so whole cards stay free for big models. `on_demand` still goes to the card with the most room, so it can wake beside the others, except a service asking no card memory, which needs no headroom and packs too, so a CPU node takes it before any card (it went to the roomiest card). Pins still come first, a running deployment keeps its card while it still fits, and ties go to the host name, then the GPU index. "Running" is the `current` a caller passes: `plan` and `apply` read the live containers first and keep each one on the card of its host whose spec hash equals the container's, so best fit moves nothing that runs unchanged; a container whose spec drifted is placed afresh. `render` reads no host and places afresh.
- `place_checked(wanted, fleet, current)`: the placement and checks of `derive_placed` for a caller that narrows the wanted set itself and keeps running deployments in place, as a control planning one node does. `derive_placed` takes the live containers (`current_from_live`). `derive_placed` and `place_checked` accept a deployment on a card-less node (it was refused as "its card is not in the budgets").
- A catalogue mount `host_path` may contain `{deployment}`, replaced at placement by each replica's name, so every replica gets its own writable `<rw root>/<deployment>` on a node. Any other `{...}` in a mount path is refused when the catalogue is loaded. A path without it hashes as before.
- `ManagedContainer.port_ip`: the host address the port is published on.

- The shipped catalogue, examples and docs name the registry `registry.example`, and a derivation that still resolves to it is refused like the all-zero digest placeholder: set the real images (same digests) in a `--catalogue` overlay. A hygiene test fails on any tracked file naming another registry host, a tS host or a person.
- Recipe requirements may name several vLLM models: every `models:` key (`vllm` and any other, such as a second fine-tuned model `reader`) derives its own `vllm-<slug>` deployment from the catalogue entry of its model id. `RecipeReqs::from_json` no longer refuses a key other than `vllm` (`DeriveError::UnknownVllmServiceKey` is gone).
- `kraken` image and service: baseline line segmentation of a page with kraken 5.3.0's bundled `blla` model, on the CPU (`gpu_memory_mib: 0` in the catalogue). `POST /page` takes the image as the body (optional `X-Page-Id`, echoed) and returns `{"lines":[{"polygon","baseline"}]}` in integer page pixels. `KR_BL_TOL` (default 3, kraken's own baseline simplification) and `KR_PAGE_S` (default 180 s per attempt; a page that times out is retried once at half size, then answered 504). `images/tests/run.sh kraken` builds it and tests it on a drawn page. `ServiceKind` gains `kraken` and `gridsep` (a name a private catalogue overlay can fill; nothing is shipped for it); the catalogue digest is the all-zero placeholder until the image is published.
- Catalogue vLLM entries take `model_path`. A catalogue entry with a zero `max_model_len`, fraction or `max_num_seqs`, or an empty mount `host_path` or `model_path`, is refused when loaded, and the error names the entry; an entry whose image digest is all zeros (an image not yet published) is refused when a recipe needs it.
- `--catalogue` can be given more than once on `render`, `plan` and `apply`; the files are layered in order and entries are merged by name.

- pero image, `/page/v2`: a line's matrix and its word alignment no longer stop at `logit_coords[1]` when PERO's greedy reading of the row has a non-blank frame after it (2.5% of lines on a 500-page set, nearly always a final `.`: PERO reads its text from the whole padded row, so the text had the mark and the matrix did not). The slice runs to that frame, at most the line's own 8 frames of right padding; `fx`/`fy` continue along the baseline at the frame spacing. `images/models/bne/tests/test_pero_compact.py` (CPU, pero-ocr on `PYTHONPATH`).

## 0.2.0

- Deploy from recipes: `render`, `plan` and `apply` derive the deployments from the recipes' requirements, a hosts file and a model catalogue, and make the hosts match. See [docs/deploy-from-recipes.md](docs/deploy-from-recipes.md).
- `plan` exits 3 when changes are pending; `--json` and `--out` for a saved plan. `apply` never stops a container without this fleet's label, moves only with `--allow-moves`, and touches deployments with active leases only with `--force-leases`.
- Optional top-level `fleet` key in `deployments.yaml`; containers carry `archaic-deploy.fleet` and `archaic-deploy.spec-hash` labels.
- Shipped catalogue in `catalogue/catalogue.yaml`; examples `examples/fleet-hosts.yaml` and `examples/fleet-local.yaml`.

## 0.1.1

- pero image: pero-ocr 0.7.0 iterates a shapely MultiPolygon, which shapely 2 forbids, so some pages returned HTTP 500 (`'MultiPolygon' object is not iterable`). The Dockerfile now patches it to `.geoms` and fails the build if the patch does not apply; `images/tests/test_pero_multipolygon.py` checks it inside the image. The pero digest in the examples and `images.lock` is updated when the image is published.
- vLLM: the examples use the official `vllm/vllm-openai:v0.33.0` (CUDA 13.0, runs on a CUDA 13.1 driver), pinned by digest. No image of ours.

## 0.1.0

First release. The Rust crates are not published to crates.io; depend on them by git tag.

### Known limits

See the README: adoption matches by label only (a file change made while the server was down needs a manual stop and start for non-vLLM services), and the HTTP resolve takes no lease, so `idle_stop` can race it (use `ensure_leased` in-process).

### archaic-deploy-core

- Deployments file: hosts (`local`, `agent`) and deployments (vLLM and service settings, placement, `always_on` or `on_demand` with `idle_stop_minutes`), validated in one place for the file and for API-created deployments (names, host and port collisions, private binds, per-GPU vLLM fractions summing to at most 1.0).
- Readiness from `/health` and, for vLLM, `/v1/models` with the declared model and `max_model_len`; a mismatch is not retried.
- GPU fit check that refuses a start and names the holders; it never stops anything to make room.
- `Manager`: apply, adoption of running labelled containers, serialised reconcile loop, restart of failed `always_on` deployments (bounded), start and unhealthy timeouts, idle stop guarded by leases, `needs` and `ensure`/`resolve`.

### archaic-deploy-docker

- Container runtime on bollard. Containers carry a label; stop, state and logs only reach labelled containers; a foreign container of the same name is never replaced.

### archaic-deploy-agent

- `archaic-deploy-agent`: HTTP agent on a GPU host, NVML GPU source, bearer key from a mode 600 file, private bind only.
- Start policy (`--allow-image-prefix`, `--allow-mount-root`): allowed image prefixes, allowed mount roots (symlinks resolved, `/`, `..` and `docker.sock` refused), private published ports, label required. Request body limit.
- Client with typed errors and per-call timeouts; a key is redacted in debug output.

### archaic-deploy-server

- `archaic-deploy-server`: applies the file, runs the reconcile loop, serves `/v1/deployments` and `/v1/needs/resolve`. A dead host or a bad declaration is reported and does not stop it. SIGTERM shuts down within 10 seconds and leaves containers running.

### archaic-deploy-cli

- `archaic-deploy`: `check`, `up [--wait-secs]`, `ls`, `status`, `stop`, `logs`, `url`, `need`; works on this machine or against a server with `--server`. Errors on stderr, exit codes 0, 1, 2.

### Images

- Dockerfiles for `pero`, `layout` and `tatr` with bases pinned by digest, a non-root user, weights mounted at `/data`; `images.lock` and `images/sync-models.sh`. The images are published in a private registry (`registry.example/archaic/deploy-<name>` is the placeholder for it), pinned by digest in `images.lock`; the GPU checklist ([docs/gpu-checklist.md](docs/gpu-checklist.md)) passed on them.

### Known limits

- Adoption covers containers archaic-deploy itself started. Model servers started by other means (a shell script, a hand-run container) are not adopted; stop them or give the deployments other ports.
- A local host needs NVML, so local hosts must be GPU hosts.
- The agent checks mount paths after resolving symlinks, but a holder of the key who can already write inside an allowed mount root could swap a directory between the check and the start. The key is root-equivalent within the policy, so this adds nothing a key holder could not do.
- When several ready deployments match a need, the first by name is chosen, not the best fit. A running one is preferred over starting another `on_demand` one.
- A one-shot `archaic-deploy up` does not supervise; run the server for restarts and idle stop.
- `layout` mounts `/data` read-only in the examples; if PaddleX writes cache metadata there, the mount must be writable (to be confirmed on the first GPU run).
- Some edge cases are untested: GPU free memory exactly at the requested size, holders without a pid, several holders.
