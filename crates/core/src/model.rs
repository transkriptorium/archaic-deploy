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
    /// `yes` or `no`: whether paid hosting is allowed. What comes out of it and of the licence says `may_be_hosted`.
    pub commercial: Option<Fact>,
    /// Why our own file may say yes over a licence that forbids it, as in a contract. Only our file gives one.
    #[serde(default)]
    pub reason: Option<String>,
    /// A licence that forbids paid hosting, in whose place `licence` has one of our own file.
    #[serde(default)]
    pub overruled: Option<Fact>,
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
    /// The paths of its files, when they were listed and there are not many. `None`: not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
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
    /// Somebody says yes and the licence says no: one of them is wrong. It counts as not known.
    Contradiction,
}

/// What people write for yes and no.
fn yes_or_no(word: &str) -> Option<bool> {
    match word.to_lowercase().as_str() {
        "yes" | "true" => Some(true),
        "no" | "false" => Some(false),
        _ => None,
    }
}

/// `NC`, `noncommercial`, `non-commercial` and the like, as words of their own.
fn forbids(licence: &Fact) -> bool {
    let l = licence.value.to_lowercase();
    let words = l.split(|c: char| !c.is_ascii_alphanumeric());
    let words: Vec<&str> = words.filter(|w| !w.is_empty()).collect();
    words.iter().any(|w| matches!(*w, "nc" | "noncommercial"))
        || words.windows(2).any(|w| w == ["non", "commercial"])
}

impl ModelFacts {
    /// Whether it may be hosted for money: what is said of just that, and what plain licences say. A no wins, except over a yes of
    /// our own file. Over a licence that forbids it that yes needs a `reason`, and any other yes is a contradiction.
    pub fn may_be_hosted(&self) -> Commercial {
        const FREE: [&str; 5] = ["apache-2.0", "mit", "bsd-2-clause", "bsd-3-clause", "isc"];
        let licence = self.licence.as_ref();
        let never = licence.filter(|l| forbids(l));
        let free = licence.is_some_and(|l| FREE.contains(&l.value.to_lowercase().as_str()));
        let word = self.commercial.as_ref();
        let ours = |f: Option<&Fact>| f.is_some_and(|f| f.from == Said::File);
        let yes = match word.map(|w| yes_or_no(&w.value)) {
            Some(Some(false)) => return Commercial::No,
            Some(Some(true)) => true,
            Some(None) if never.is_none() => return Commercial::Unknown,
            _ => free,
        };
        let our_yes = ours(word) || free && ours(licence);
        let forbidden = never.is_some() || self.overruled.is_some();
        match (yes, forbidden) {
            (true, false) => Commercial::Yes,
            (true, true) if our_yes && self.reason.is_some() => Commercial::Yes,
            // our own licence against the yes of somebody else
            (true, true) if ours(never) && !our_yes => Commercial::No,
            (true, true) => Commercial::Contradiction,
            (false, true) => Commercial::No,
            (false, false) => Commercial::Unknown,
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

/// Whether `path` is what `pattern` names: the same letters, with one `*` in a name for any letters within it (never across `/`).
fn is_match(pattern: &str, path: &str) -> bool {
    let (p, t): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), path.split('/').collect());
    let one = |p: &str, t: &str| match p.split_once('*') {
        None => p == t,
        Some((a, b)) => t.len() >= a.len() + b.len() && t.starts_with(a) && t.ends_with(b),
    };
    p.len() == t.len() && p.iter().zip(&t).all(|(p, t)| one(p, t))
}

/// The files of a model that a service takes (`ServesModels::files`), in the order they were listed. No patterns: all of them.
pub fn select_files(files: &[ModelFile], patterns: &[String]) -> Vec<ModelFile> {
    files
        .iter()
        .filter(|f| patterns.is_empty() || patterns.iter().any(|p| is_match(p, &f.path)))
        .cloned()
        .collect()
}

/// What goes to a node: the files that a service takes. A model that holds none of them is refused with a reason that says so, before
/// anything is sent.
pub fn take_files(
    service: &str,
    files: &[ModelFile],
    patterns: &[String],
) -> Result<Vec<ModelFile>, ModelError> {
    let taken = select_files(files, patterns);
    match taken.is_empty() {
        true => Err(ModelError(format!(
            "this model holds none of the files that {service} takes"
        ))),
        false => Ok(taken),
    }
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
    /// `wants` are the paths that the service takes; the model holds none of them.
    Files,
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
        // only `architectures` may be empty: any. Case does not count: tags are written by people
        if !wants.is_empty()
            && !has
                .as_ref()
                .is_some_and(|h| wants.iter().any(|w| w.eq_ignore_ascii_case(h)))
        {
            let wants = wants.clone();
            no.push(Misfit { code, wants, has });
        }
    }
    if let Some(paths) = &m.files
        && !s.files.is_empty()
        && !paths.iter().any(|p| s.files.iter().any(|w| is_match(w, p)))
    {
        no.push(Misfit {
            code: Misfits::Files,
            wants: s.files.clone(),
            has: None,
        });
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

/// Whether `name` is what `pattern` says: `*` stands for any letters, also none, and nothing else is special; the whole name has to match.
fn like(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let [first, rest @ ..] = parts.as_slice() else {
        return false;
    };
    let Some(mut at) = name.strip_prefix(first) else {
        return false;
    };
    let Some((last, middle)) = rest.split_last() else {
        return at.is_empty();
    };
    for m in middle {
        match at.find(m) {
            Some(i) => at = &at[i + m.len()..],
            None => return false,
        }
    }
    at.ends_with(last)
}

/// Our own facts of models nobody has tagged: a list of entries, each for a model or for one version of it, by its name or, with `*` in it, by a pattern.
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
    /// Also `true`, which is no text in YAML.
    commercial: Option<serde_yaml::Value>,
    /// Why it may be hosted for money although its licence says no.
    reason: Option<String>,
    data: Option<String>,
}

impl OurFact {
    fn commercial(&self) -> Option<bool> {
        match self.commercial.as_ref()? {
            serde_yaml::Value::Bool(b) => Some(*b),
            v => yes_or_no(v.as_str()?),
        }
    }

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
            serde_yaml::from_str(yaml).map_err(|e| ModelError(crate::without_value(&e)))?;
        let mut seen = BTreeSet::new();
        for f in &all {
            let who = format!("{} {}", f.source, f.name);
            if f.commercial.is_some() && f.commercial().is_none() {
                return Err(ModelError(format!("{who}: `commercial` is yes or no")));
            }
            if f.reason.as_ref().is_some_and(|r| r.trim().is_empty()) {
                return Err(ModelError(format!("{who}: `reason` is empty")));
            }
            if !seen.insert((&f.source, &f.name, f.version())) {
                return Err(ModelError(format!("{who}: there twice")));
            }
        }
        Ok(Self(all))
    }

    /// Adds what is missing, and wins over a card. A tag in the registry stays, and so does what the files themselves show: they are
    /// what is handed over. Licence and `commercial` are ours to say: there our file wins over a tag too.
    pub fn fill(&self, source: &str, name: &str, version: &str, facts: &mut ModelFacts) {
        // an entry by the exact name goes before one by a pattern, and for each the one for this very version before the one for all
        let mine = |v: Option<&str>, exact: bool| {
            let same = |f: &&OurFact| {
                f.source == source
                    && match exact {
                        true => f.name == name,
                        false => f.name.contains('*') && like(&f.name, name),
                    }
            };
            let mut all = self.0.iter().filter(same);
            all.find(|f| f.version().as_deref() == v)
        };
        let order = [
            mine(Some(version), true),
            mine(None, true),
            mine(Some(version), false),
            mine(None, false),
        ];
        for o in order.into_iter().flatten() {
            for (to, from) in [
                (&mut facts.task, &o.task),
                (&mut facts.format, &o.format),
                (&mut facts.architecture, &o.architecture),
                (&mut facts.data, &o.data),
            ] {
                let stays = |f: &Fact| f.from != Said::Card;
                if !to.as_ref().is_some_and(stays) && from.is_some() {
                    *to = from.as_deref().and_then(|v| Fact::new(v, Said::File));
                }
            }
            let ours = |f: &Option<Fact>| f.as_ref().is_some_and(|f| f.from == Said::File);
            let mut said = false;
            if let Some(l) = o.licence.as_deref().and_then(|l| Fact::new(l, Said::File))
                && !ours(&facts.licence)
            {
                facts.overruled = facts.licence.replace(l).filter(forbids);
                said = true;
            }
            if let Some(yes) = o.commercial()
                && !ours(&facts.commercial)
            {
                facts.commercial = Fact::new(if yes { "yes" } else { "no" }, Said::File);
                said = true;
            }
            if said && facts.reason.is_none() {
                facts.reason = o.reason.as_deref().map(|r| clean(r, MAX_TEXT));
            }
        }
    }
}
