# archaic-deploy

Starts, configures and watches the model servers that archaic-recipes need.

Status: early development, nothing is released yet. Licence: PolyForm Noncommercial 1.0.0.

## Hosts

Images are never pulled by archaic-deploy: each host must already have the image of every deployment (`docker pull` it first). A deployment whose image is absent fails to start with "No such image". Containers named like a deployment but not created by archaic-deploy are never replaced.

### Agent

`archaic-deploy-agent --bind <private ip> --key-file <file> --allow-image-prefix <prefix>... [--allow-mount-root <dir>...] [--port 7070]`

- `--bind` must be a loopback, RFC1918 or unique-local address; `0.0.0.0` and public addresses are refused.
- `--key-file` holds the bearer key and must not be readable by group or others (mode 600). Every route except `/healthz` needs `Authorization: Bearer <key>`.
- `--allow-image-prefix` (repeatable, at least one): an image to start must begin with one of these.
- `--allow-mount-root` (repeatable, none by default): host directories a container may mount. `/`, paths with `..` and any `docker.sock` are always refused.
- Published ports must bind a private address, and containers must carry the archaic-deploy label. Stop, state and logs only reach containers archaic-deploy created; others answer 404.

Threat model: the key is root-equivalent within this policy and no further. Anyone holding it can run any allowed image with any allowed mount on the host, so keep it in a mode 600 file, give each agent its own key, and keep the listening address on a private network. The policy, not the key, is what stops a leaked key from becoming arbitrary root on the host.
