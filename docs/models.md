# Models

A model is one version of one name in one source. `archaic-deploy-catalogue` reads them; nothing is written to a source.

| Source | Version | Files | Sums |
|---|---|---|---|
| `mlflow` | the number in its registry; `@inference` is what that alias means now, `@latest` the highest that is ready | of its own run (`runs:/...`, which the version must name as its run) or of the logged model (`models:/m-...`), always through MLflow | MLflow has none: known once somebody read the files |
| `huggingface` | the commit, all 40 digits, of a model the settings name; the Hub is not searched, and a branch or a tag is refused because it can move | what its format needs, at that commit | of big files; the small ones are known once somebody read them, and are compared with git's own sum |
| `folder` | `<root>/<name>/<version>/` | everything in it | `SHA256SUMS` beside them, as `sha256sum` writes it, over every file; without it the model is not given. A list takes them as they stand; whoever fetches the files compares each one |

A version's size and measures are asked for until its size is known, or its files turn out to lie outside of MLflow, and then kept, as a version does not change; its aliases and tags are read each time. A reading that runs out of time lists every version, says how many it has not looked at yet, and the next one goes on with them. A run that gets measures after its model was registered shows them only after a restart.

A file that is longer or shorter than it was listed ends in an error. A change that keeps the length is seen only by the sum.

**Nothing that stands in an entry of MLflow is ever called:** not its source, not a link, a tag or a description. But MLflow itself connects to the place where a run or a logged model says its files are, when somebody asks for the list of them, whoever wrote that place there. So files are asked for only where they lie in MLflow's own store (`mlflow-artifacts:/`), at its own address, or in a store that the settings name (`MlflowCfg::stores`, as `s3://bucket/folder`). Of any other model the list says all but its size, and its files are refused.

A model is pinned by `sha256:` over the lines `<sha256>  <size>  <path>` of its files, sorted by path.

## What a model says of itself

In MLflow as tags, on the version or else on the model:

| Tag | Example |
|---|---|
| `archaic.task` | `line-reading` |
| `archaic.format` | `torch` |
| `archaic.architecture` | `crnn` |
| `archaic.licence` | `Apache-2.0` |
| `archaic.commercial` | `yes` or `no` (also `true` and `false`, in any case): whether paid hosting is allowed, see below |
| `archaic.data` | what it was trained on, in words |

The `architecture` and `task` of a model may also stand in a tag without the prefix (`architecture`, in any case of the key); the prefixed tag wins. No other fact is read from a bare tag. What a service says it can serve (`tasks`, `formats`, `architectures`) is compared with them without regard to case.

A model of Hugging Face says it in its card: task, licence (of its own: by its name) and architecture; the format is told by its files. A big file comes from another host, so those are on a list (`.hf.co`), and the token goes to the Hub alone.

Only the files that one format needs are handed over: its weights, and settings, words and texts beside them. Such a settings file is no program, but a loader may do what it names: some `.yaml` name the classes to be made, and an `auto_map` in `config.json` can point to code in another repository, which a loader that trusts remote code fetches by itself. So a service that loads models of others should not trust remote code and should have no way out to the internet. With several formats it is the first of safetensors, gguf, onnx, paddle and torch, or the one the settings name for that model. All weights of that format come, also when a repository has the same model in several sizes. Two things can run code where a model is loaded, and the facts say so: weights that are pickle files (`pickle`, all of torch's), and code of its own (`own_code`). That code comes along only when the settings allow it for that model by name. A model whose authors ask for something first is `gated`.

A list of ours adds facts and corrects what a card says. A tag wins over the list, fact by fact, but for the licence and `commercial`, and so does the format that the files themselves show, as they are what is handed over (`HfModel.format` picks another one):

A name may hold `*`, which stands for any letters (also none) and nothing else; the whole name has to match. Write it in quotes, as YAML takes a `*` at the start for something else. So a family, and what colleagues register next week, needs no new line: `name: "*-lines-htr"`. For each fact the entry with the exact name goes before one with a pattern, and (as for every entry) the one for the version before the one for all; a tag in MLflow goes before both.

```yaml
- {source: mlflow, name: "*-lines-htr", format: torch}
- {source: mlflow, name: lines-htr, task: line-reading, licence: Apache-2.0}
- {source: mlflow, name: lines-htr, version: 3, format: torch}
```

Each fact says who says it (`from`): `tag`, `file` (this list), `card`, or `files`.

### Whether it may be hosted for money

`may_be_hosted` answers `yes`, `no`, `unknown` or `contradiction`. **Only a `yes` is a yes:** a contradiction counts as not known.

- Without a word of its own, Apache-2.0, MIT, BSD and ISC count as yes. A licence with NC, `noncommercial`, `non-commercial` or `non commercial` counts as no. All others are not known.
- For the licence and for `commercial` our list wins over tags and cards, in both directions.
- Except for a yes of ours, a no wins over a yes, whoever says it.
- A yes of ours over a licence that forbids it needs a `reason` beside it, such as a contract. Without one it is a contradiction. The same when the list replaces a licence that forbids it by one that allows it.
- A tag that says yes beside a tag or card whose licence says no is a contradiction.

```yaml
- {source: folder, name: old-letters, commercial: no}
- {source: huggingface, name: example/pages, commercial: yes, reason: "contract 12 with the author"}
```

A service lists in its description which tasks, formats, architectures and size it can serve. What nobody says of a model does not fit.
