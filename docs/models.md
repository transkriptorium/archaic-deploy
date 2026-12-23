# Models

A model is one version of one name in one source. `archaic-deploy-catalogue` reads them; nothing is written to a source.

| Source | Version | Files | Sums |
|---|---|---|---|
| `mlflow` | the number in its registry; `@inference` is what that alias means now, `@latest` the highest that is ready | of its own run (`runs:/...`, which the version must name as its run) or of the logged model (`models:/m-...`), always through MLflow | MLflow has none: known once somebody read the files |
| `huggingface` | the commit, all 40 digits, of a model the settings name; the Hub is not searched, and a branch or a tag is refused because it can move | everything in the repository at that commit | of big files; the small ones are known once somebody read them |
| `folder` | `<root>/<name>/<version>/` | everything in it | `SHA256SUMS` beside them, as `sha256sum` writes it, over every file; without it the model is not given. A list takes them as they stand; whoever fetches the files compares each one |

A version's size and measures are asked for until its size is known, or its files turn out to lie outside of MLflow, and then kept, as a version does not change; its aliases and tags are read each time. A reading that runs out of time lists every version, says how many it has not looked at yet, and the next one goes on with them. A run that gets measures after its model was registered shows them only after a restart.

A file that is longer or shorter than it was listed ends in an error. A change that keeps the length is seen only by the sum.

A model is pinned by `sha256:` over the lines `<sha256>  <size>  <path>` of its files, sorted by path.

## What a model says of itself

In MLflow as tags, on the version or else on the model:

| Tag | Example |
|---|---|
| `archaic.task` | `line-reading` |
| `archaic.format` | `torch` |
| `archaic.architecture` | `crnn` |
| `archaic.licence` | `Apache-2.0` |
| `archaic.commercial` | `yes` or `no`: whether paid hosting is allowed. Without it Apache-2.0, MIT, BSD and ISC count as yes, a licence with NC as no, all others as not known |
| `archaic.data` | what it was trained on, in words |

A model of Hugging Face says it in its card: task, licence (of its own: by its name) and architecture; the format is told by its files. A big file comes from another host, so those are on a list (`.hf.co`), and the token goes to the Hub alone.

A model nobody has tagged gets its facts from a list of ours. A tag wins, fact by fact:

```yaml
- {source: mlflow, name: lines-htr, task: line-reading, licence: Apache-2.0}
- {source: mlflow, name: lines-htr, version: 3, format: torch}
```

A service lists in its description which tasks, formats, architectures and size it can serve. What nobody says of a model does not fit.
