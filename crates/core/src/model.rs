//! What a model is to us, wherever it comes from: exactly which files, what is said of it, and whether a service can
//! serve it. What a source says is text from outside: cleaned here, never trusted.

use std::collections::BTreeSet;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{MAX_TEXT, ServesModels, clean};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ModelError(pub String);

/// Who says a fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Said {
    /// A tag of the model in its registry.
    Tag,
    /// Our own file of facts, for a model nobody has tagged.
    File,
    /// The model's card.
    Card,
    /// The names of its files.
    Files,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    pub value: String,
    pub from: Said,
}

impl Fact {
    /// `None` when nothing is left to show.
    pub fn new(value: &str, from: Said) -> Option<Fact> {
        let value = clean(value, MAX_TEXT);
        (!value.is_empty()).then_some(Fact { value, from })
    }
}

/// What is said of a model. `None`: nobody says it, and nothing guesses it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFacts {
    pub task: Option<Fact>,
    pub format: Option<Fact>,
    pub architecture: Option<Fact>,
    pub licence: Option<Fact>,
    /// `yes` or `no`: whether paid hosting is allowed.
    pub commercial: Option<Fact>,
    /// What it was trained on.
    pub data: Option<Fact>,
    /// Of what is handed over.
    pub size_bytes: Option<u64>,
    /// The weights are pickle files, which can run code when they are loaded. `None`, here and below: nobody looked.
    #[serde(default)]
    pub pickle: Option<bool>,
    #[serde(default)]
    pub own_code: Option<OwnCode>,
    /// Its authors ask for something before they give it, as that their terms are accepted.
    #[serde(default)]
    pub gated: Option<bool>,
}

/// Code that a model brings and that a program may run when it loads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnCode {
    None,
    /// It has some, and it is not handed over: the model may not load without it.
    LeftOut,
    /// Our settings allow it for this model.
    HandedOver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Commercial {
    Yes,
    No,
    Unknown,
}

impl ModelFacts {
    /// Whether it may be hosted for money: what is said of just that, else what plain licences say.
    pub fn may_be_hosted(&self) -> Commercial {
        if let Some(c) = &self.commercial {
            return match c.value.as_str() {
                "yes" => Commercial::Yes,
                "no" => Commercial::No,
                _ => Commercial::Unknown,
            };
        }
        let Some(l) = &self.licence else {
            return Commercial::Unknown;
        };
        let l = l.value.to_lowercase();
        const FREE: [&str; 5] = ["apache-2.0", "mit", "bsd-2-clause", "bsd-3-clause", "isc"];
        if FREE.contains(&l.as_str()) {
            Commercial::Yes
        } else if l
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| matches!(w, "nc" | "noncommercial"))
        {
            Commercial::No
        } else {
            Commercial::Unknown
        }
    }
}

/// One version of one model, as its source has it now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelVersion {
    /// The id of its source, as in `mlflow`.
    pub source: String,
    pub name: String,
    pub version: String,
    /// False while its source still takes it in, or failed to: it can't be deployed.
    pub ready: bool,
    /// The aliases that mean this version now.
    pub aliases: Vec<String>,
    pub facts: ModelFacts,
    pub measures: Vec<Measure>,
    /// Unix seconds.
    pub created: Option<u64>,
    /// False: its size or its measures could not be read just now. Those of an earlier reading still count, as a version does not
    /// change.
    #[serde(default = "yes")]
    pub whole: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Measure {
    pub name: String,
    pub value: f64,
}

/// `3`, or `@inference` for the version an alias means at that moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionAsk {
    Exact(String),
    Alias(String),
}

impl FromStr for VersionAsk {
    type Err = ModelError;
    fn from_str(s: &str) -> Result<Self, ModelError> {
        let (word, alias) = match s.strip_prefix('@') {
            Some(a) => (a, true),
            None => (s, false),
        };
        let ok = (1..=128).contains(&word.len())
            && word
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        match (ok, alias) {
            (false, _) => Err(ModelError(
                "a version is a word, or `@` and an alias".into(),
            )),
            (_, true) => Ok(Self::Alias(word.into())),
            (_, false) => Ok(Self::Exact(word.into())),
        }
    }
}

impl std::fmt::Display for VersionAsk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(v) => f.write_str(v),
            Self::Alias(a) => write!(f, "@{a}"),
        }
    }
}

/// One file of a model, by its path within the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFile {
    pub path: String,
    pub size: u64,
    /// 64 lower case hex digits; `None` when the source does not say it, until the file was read once.
    pub sha256: Option<String>,
}

/// A path that stays in the model's folder: relative, of plain names, with nothing hidden in it.
pub fn check_model_path(p: &str) -> Result<(), ModelError> {
    let plain = |n: &str| !matches!(n, "" | "." | "..") && !n.contains('\\') && clean(n, 256) == n;
    match p.len() <= 1000 && p.split('/').all(plain) {
        true => Ok(()),
        false => Err(ModelError(format!(
            "{}: not a plain path within the model",
            clean(p, 100)
        ))),
    }
}

fn is_sha256(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What a model is pinned by: `sha256:` over the lines `<sha256>  <size>  <path>` of its files, sorted by path.
pub fn digest_of(files: &[ModelFile]) -> Result<String, ModelError> {
    let mut lines = Vec::new();
    let mut seen = BTreeSet::new();
    for f in files {
        check_model_path(&f.path)?;
        let sha = f.sha256.as_deref().filter(|h| is_sha256(h));
        let sha = sha.ok_or_else(|| ModelError(format!("{}: its sha256 is not known", f.path)))?;
        if !seen.insert(&f.path) {
            return Err(ModelError(format!("{}: there twice", f.path)));
        }
        lines.push((&f.path, format!("{sha}  {}  {}\n", f.size, f.path)));
    }
    if lines.is_empty() {
        return Err(ModelError("the model has no files".into()));
    }
    lines.sort();
    let text: String = lines.into_iter().map(|(_, l)| l).collect();
    let hex: String = Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(format!("sha256:{hex}"))
}

/// Why a service cannot serve a model: words and figures, no sentence, for a page to say in its reader's language.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Misfit {
    pub code: Misfits,
    pub wants: Vec<String>,
    /// `None`: nobody says it.
    pub has: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Misfits {
    Task,
    Format,
    Architecture,
    /// `wants` is the most.
    SizeMib,
}

/// Whether the service can serve the model, by what each says. A fact that nobody says is a reason too.
pub fn fits(s: &ServesModels, m: &ModelFacts) -> Result<(), Vec<Misfit>> {
    let mut no = Vec::new();
    for (code, wants, fact) in [
        (Misfits::Task, &s.tasks, &m.task),
        (Misfits::Format, &s.formats, &m.format),
        (Misfits::Architecture, &s.architectures, &m.architecture),
    ] {
        let has = fact.as_ref().map(|f| f.value.clone());
        // only `architectures` may be empty: any
        if !wants.is_empty() && !has.as_ref().is_some_and(|h| wants.contains(h)) {
            let wants = wants.clone();
            no.push(Misfit { code, wants, has });
        }
    }
    if let Some(max) = s.max_mib {
        let has = m.size_bytes.map(|b| b.div_ceil(1 << 20));
        if has.is_none_or(|h| h > max) {
            no.push(Misfit {
                code: Misfits::SizeMib,
                wants: vec![max.to_string()],
                has: has.map(|h| h.to_string()),
            });
        }
    }
    if no.is_empty() { Ok(()) } else { Err(no) }
}

/// Our own facts of models nobody has tagged: a list of entries, each for a model or for one version of it.
#[derive(Debug, Clone, Default)]
pub struct OurFacts(Vec<OurFact>);

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct OurFact {
    source: String,
    name: String,
    /// Every version when absent.
    #[serde(default)]
    version: Option<serde_yaml::Value>,
    task: Option<String>,
    format: Option<String>,
    architecture: Option<String>,
    licence: Option<String>,
    commercial: Option<String>,
    data: Option<String>,
}

impl OurFact {
    /// `version: 3` is what people write.
    fn version(&self) -> Option<String> {
        self.version.as_ref().map(|v| match v {
            serde_yaml::Value::String(s) => s.clone(),
            v => serde_yaml::to_string(v)
                .unwrap_or_default()
                .trim()
                .to_owned(),
        })
    }
}

impl OurFacts {
    pub fn from_yaml(yaml: &str) -> Result<Self, ModelError> {
        let all: Vec<OurFact> =
            serde_yaml::from_str(yaml).map_err(|e| ModelError(e.to_string()))?;
        let mut seen = BTreeSet::new();
        for f in &all {
            let who = format!("{} {}", f.source, f.name);
            if !matches!(f.commercial.as_deref(), None | Some("yes" | "no")) {
                return Err(ModelError(format!("{who}: `commercial` is yes or no")));
            }
            if !seen.insert((&f.source, &f.name, f.version())) {
                return Err(ModelError(format!("{who}: there twice")));
            }
        }
        Ok(Self(all))
    }

    /// Adds what is missing, and wins over a card. A tag in the registry stays, and so does what the files themselves show: they are
    /// what is handed over.
    pub fn fill(&self, source: &str, name: &str, version: &str, facts: &mut ModelFacts) {
        // the entry for this very version first
        let mine = |v: Option<&str>| {
            let same = |f: &&OurFact| f.source == source && f.name == name;
            let mut all = self.0.iter().filter(same);
            all.find(|f| f.version().as_deref() == v)
        };
        for o in [mine(Some(version)), mine(None)].into_iter().flatten() {
            for (to, from) in [
                (&mut facts.task, &o.task),
                (&mut facts.format, &o.format),
                (&mut facts.architecture, &o.architecture),
                (&mut facts.licence, &o.licence),
                (&mut facts.commercial, &o.commercial),
                (&mut facts.data, &o.data),
            ] {
                let stays = |f: &Fact| f.from != Said::Card;
                if !to.as_ref().is_some_and(stays) && from.is_some() {
                    *to = from.as_deref().and_then(|v| Fact::new(v, Said::File));
                }
            }
        }
    }
}
