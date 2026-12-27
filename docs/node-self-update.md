# A node that updates itself

Design of the self-update of `archaic-deploy-node`, as built. The control's side (what it asks for, when, and what it shows) is
described here only as far as the node depends on it.

## What it is

A node is one container: the node program, the machine's Docker socket, the host network and a state folder with its key. To
update, the running node (the old one) pulls the new image by digest and starts a second node container beside itself with the same
settings. The new node proves that it works while the old one still serves. Then the old one gives up its charge, the new one takes
it, and the old one ends the calls that run through it and stops being used. The service containers are never touched: same ids, same
start times.

## One in charge: `charge.lock`

Exactly one node acts on the machine's containers and writes the state folder. It is the one that holds an exclusive `flock` on
`charge.lock` in the state folder. The kernel drops the lock with the process, so a crash, a kill or a reboot leaves nobody in
charge for a moment and never two. Both containers mount the same folder, so they share one inode and one lock.

- A node that is not in charge reads and carries calls. Its API answers 503 `handing_over` to everything that is not a read, a `/svc`
  call or the lease counts, its reconcile and drain loops do nothing, and it makes no key.
- A normal start takes the lock first (and waits for it), then reads its state. Nothing else writes the folder.
- The state folder also holds `update.json` (the record of an attempt, written by whoever is in charge, mode 600) and `format`.

## The pause

The new image is pulled first, which can take minutes and disturbs nobody (step `pulling`). Then the node says `pausing` in its heartbeat and
waits for the control's `POST /node/v1/go`: the control holds new work back first. Only then the second container is made (step
`starting`), and the pause lasts until the new node has the charge, or the update has failed and the old node goes on. It has a limit,
`--update-accept-secs` (120), counted from the go: not in charge by then, the new container is removed and the old node goes on.

During the pause what runs is finished through the old node, streamed answers too (the calls through it are never cut). The node itself
answers 409 `updating` ("this node is being updated; this works again in about a minute") to a plan phase, a start, a stop or a removal;
reading and the calls go on. Without the go (60 s) the pause does not begin and nothing is made; that, and a pull that fails, are
`transient`: before the pause, nobody's fault, and the control may ask again. A failure after the pause began is not asked again by
itself.

## Calls shared with the new node

The new node, standing by, also answers `/svc/{deployment}` as the node does (it finds the running container of the deployment by its
label and the published loopback port; it starts and changes nothing), but only for a control that gave it a call, and the control gives
it none before it has proved, on that one tunnel: its key (the handshake and the pinned control), the token that the old node made (the
old node reports its hash), its container id, its image as Docker has it, and the attempt's id, all as the old node reports them and
as the control asked for (the image digest of the control's own update), the same running containers as the old node, and a health
answer through it for each ready service. Then new calls go to both nodes in turn until it is sure (five real calls, or 30 s on a quiet
node, without a failure of the tunnel or of the node). A call that fails on its way before a byte of the answer is sent again through the
old node, once, and ends the sharing: the control tells the old node `POST /node/v1/abort`, which removes the new container. When it
is sure the old node is asked to hand over; the new node finishes the calls it was given before it closes its standby tunnel, and
while the charge changes hands the control holds new calls for the new node's tunnel (at most 30 s).

**Everything behind `/svc` is pure computing:** input in, answer out, nothing stored, nothing sent on. That is why a call may be sent
again. A new kind of service with side effects must not be added without changing this (see `ServiceKind` in `crates/core`).

## 1. The handover

1. The control sends `POST /node/v1/update {image, version?, allow_older?, retry?}` over the node's tunnel. The old node checks it
   (see 6), writes the attempt to `update.json` with a random token, pulls the image, and makes the new container: the settings of
   its own container read from Docker, with the image, the name (`<name>-<12 digits of the digest>`), the labels, a few `ARCHAIC_NODE_*`
   variables (who made it, the old version and state format; no token) and `--restart unless-stopped` changed. Same state folder,
   key, network, mounts, command line.
2. The new node sees in `update.json` that it is the new one of an attempt. It reads its state **without writing** (`control.json`,
   the key, `desired.json`), lists the machine's containers of its fleet, checks that it is not older and keeps the same state
   format, and dials the control as a **standby successor**: the same key, the same pinned control (both from the state folder; an
   update cannot change them), a tunnel that serves only `GET /node/v1/events`, with the headers `archaic-deploy-successor: standby`
   and the token. It heartbeats with its own list of containers.
3. The control keeps the standby tunnel **beside** the node's, replaces nothing and cuts nothing. When the standby has heartbeated at
   least twice, the node is up and both list the same containers, it asks the old node `POST /node/v1/handover {token}` over the node's
   own tunnel. The old node compares the token with the one it wrote. Time never accepts a successor, nor does a node that is missing:
   a standby that sees no node connected stays a standby. A wrong or used token is answered 403.
4. The old node holds off its own plan phases (`409 applying` if one runs, which the control retries), stops acting, writes
   the step `handing_over` and **releases the lock**. The token is void from then on.
5. The new node, which tries the lock every half second, takes it, drops the standby tunnel, loads its state as every start does and
   dials the real tunnel with `archaic-deploy-successor: charge`. The control makes it the node's tunnel and keeps the old tunnel open
   until it ends by itself, so the calls that run through it are not cut. New calls go to the new node.
6. The old node waits until no call runs through it, at most `--update-calls-secs` (600), then closes its tunnel and does not dial
   again. It stays an idle process.
7. The new node, having been in charge for `--update-prove-secs` (600), writes `last: ok` and tells Docker not to restart the old
   container. The old node, which has no calls left by then, sees that in `update.json` and ends: **stopped, not removed**, so it
   cannot come back at a reboot. At the next update that stopped container is removed. (The new node does not stop it from outside:
   that could cut a call that still runs through it.)

Calls of several minutes are finished as long as they end within `--update-calls-secs`; only then are they cut.

## 2. The way back

- **The new container does not start, or ends, or is restarted by Docker** before it has the charge: the old node removes it, writes
  `last: failed` with Docker's reason and the end of what the container said, and goes on as if nothing had happened.
- **It starts but is not accepted** within `--update-accept-secs` (300): removed, same.
- **It is accepted, the old node gave up the charge, and the new one does not take it** within `--update-take-secs` (60): the old
  node takes the lock back (nobody changed anything), removes the new container and goes on without a restart.
- **After the new node has the charge** the way back is Docker's: the new container has `unless-stopped` and is restarted if it ends. The new node was proved before the charge changed hands (it answered the calls that were shared with it), so the old node does not take the charge back; it only waits idle for the proof, and when nobody holds the charge for 30 s in a row it gives its own restart policy back and restarts, which takes the charge and writes the attempt off. Not proven while the record cannot be written (a full disk): the old node is then left as it is. The stopped old container stays for a way back by hand.
- **The same image is not tried again.** A failure after the container was made puts the image in `failed` in `update.json`; the next
  command for it is answered 409 `failed_before` unless it says `retry`. The control stops its round at the first failure.

## 3. Containers of the machine

The new node never starts or stops them. It finds them as every start does: by the fleet label (`archaic-deploy.fleet`), the
`started-by` and deployment labels and the spec hash, from the fleet name in `control.json`, and adopts them from `desired.json`. The
tests check the container ids and start times before and after every case.

## 4. What starts a node

Docker's own restart policy on the node's container: the new container is made with `unless-stopped`. After a reboot Docker starts
whatever was running; the lock decides who is in charge, and a node that finds `update.json` naming it as the old node of an unfinished
attempt waits and watches instead of taking charge over the new one. The old container is stopped with `--restart no`, so it stays
stopped.

A systemd unit around `docker run --rm` would fight with this: `--rm` removes the container when it ends and the unit would start the
old image again. So **a node whose container has no restart policy, or is removed when it ends, does not update itself**: it reports
that (`update.off`) and the control skips it. An installation that has the unit moves to the policy once, by hand (docs/node.md,
"Updating the node itself"); version 0.8.0 cannot do it itself.

## 5. Who decides

The control, from its own settings: the node image it wants (by digest, from the allowed registry; the one that belongs to the
control's own version unless the settings name another one), and whether nodes follow by themselves (default) or only when a staff
admin says so. One node after the other, the first failure stops the round, never while a plan is applied on that node. The node does
not look at any of that: it decides only whether the command is allowed (6).

## 6. Safety

An update command is the power to run a program with the machine's Docker socket. So:

- only over the pinned tunnel (the only way the API is reached);
- only an image **by digest**, from the registry of the node's own `--allow-registry`, and only the repository that the node's own
  settings allow for itself (`--self-update-repository`, by default the repository of its own image);
- **switched off** in the node's own settings with `--no-self-update`, which no command overrides; also off when its container is
  owned by a compose project (compose replaces it) or has no restart policy;
- **no older version** than the running one unless the command says `allow_older`, which an admin has to say by name; the new node
  checks its own version against the old one's, not what the command claims;
- **the control it follows cannot change**: the command has no field for it (unknown fields are refused), and the new node takes the
  control's address and pinned keys from the state folder;
- the token that opens a handover is made by the old node for this one attempt, is kept only in `update.json` (mode 600) and not in the
  new container's environment, and is void after its one use or the end of the attempt;
- **state formats**: `format` in the state folder says which format the files have (1 now; a missing file is 1). A new node whose
  format differs from the old one's refuses to run as a successor (exit code 2) and is removed: that is not a self-update, because the
  way back would read files it cannot. A node that finds a newer format than it knows does not start. Whoever changes a format updates
  by hand, once, knowing that there is no way back.

## 7. The gateway's own node

Compose owns that container: it is updated with the gateway by compose. A node whose container has the label
`com.docker.compose.project` does not update itself and says so; nothing here names or touches that node.

## 8. What is seen

The heartbeat carries `update` (`off`, `now`, `last`), sent only to a control that asks for it. The control shows, for each node, its
version, the version wanted and the last update with its result.

## Who is in charge when the control is away

The lock is the machine's, not the control's. A node that holds it keeps it for as long as it runs, whatever the control or the network
does. The old node, idle after the handover, looks at the lock once a second and acts only when it has been free for 30 seconds in a row,
which a healthy new node never allows; so with the control away for two minutes right after the handover nobody takes the charge from
the new node, which writes `last: ok` after its 60 seconds without the control, and the old node ends. There is a test for it.

## What is written about a failed node

The reason of a failed update carries the exit code and the last three lines that the new container wrote, each clipped to 200 characters
and cleaned of control characters. That is what the node program itself writes to its output, never its environment or its settings. An
image that is not the node program could write anything there; that is why only an image that says (labels) that it can follow another
node is made, and why the lines are short and shown as text only.

## Image labels

An image is made into a node only when it carries `archaic-deploy.node.follows=1` and `archaic-deploy.node.version`, and the version is the
one the control named. An image from before this change has neither and is refused before anything is made: it would take the charge
without lock, token or acceptance.
