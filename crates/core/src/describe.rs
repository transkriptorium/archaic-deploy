//! What a service's image says about itself: one label, `archaic-deploy.service`, holding JSON. Whoever builds an image
//! writes it, so nothing in it is trusted: texts are cut and cleaned, and no address in it is ever called.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    DeploymentName, LABEL_DEPLOYMENT, LABEL_FLEET, LABEL_SERVICE, LABEL_SPEC_HASH, LABEL_STARTED_BY,
};

/// The newest form of the description this program reads.
pub const DESCRIPTION_SCHEMA: u32 = 1;
const MAX_LABEL: usize = 16 << 10;
/// The most characters of a text for people.
pub const MAX_TEXT: usize = 500;
/// Where a description's `args` and `env` name the model's folder.
pub const PATH_PLACEHOLDER: &str = "{path}";

/// `<field>: <why>`, as in `memory.gpu.gpu_mib: must be above 0`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {why}")]
pub struct DescribeError {
    pub field: String,
    pub why: String,
}

fn bad(field: impl Into<String>, why: impl Into<String>) -> DescribeError {
    DescribeError {
        field: field.into(),
        why: why.into(),
    }
}

/// A text by language code.
pub type Texts = BTreeMap<String, String>;

/// Fields it does not know are left aside, so an image made for a later version is still listed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceDescription {
    pub schema: u32,
    pub name: DeploymentName,
    pub version: String,
    #[serde(default)]
    pub title: Texts,
    /// Where it takes its calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Port name to the engine's type name.
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub outputs: BTreeMap<String, String>,
    #[serde(default = "health")]
    pub health: String,
    pub memory: Memory,
    /// The models it can serve; without it, none of ours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ServesModels>,
    #[serde(default)]
    pub settings: Vec<Setting>,
}

fn health() -> String {
    "/health".into()
}

/// What it needs without a card and with one. One left out: it does not run that way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<CpuMemory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<GpuMemory>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuMemory {
    pub ram_mib: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuMemory {
    pub ram_mib: u32,
    pub gpu_mib: u32,
}

/// Which models a service can serve and how it is told which one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServesModels {
    /// It does not start without one.
    #[serde(default)]
    pub required: bool,
    pub tasks: Vec<String>,
    pub formats: Vec<String>,
    /// Empty: any.
    #[serde(default)]
    pub architectures: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_mib: Option<u64>,
    /// The folder in the container where the model's files are.
    pub path: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Which of a model's files it takes, by path, `*` standing for any letters within one name: `*.ckpt`, `config.yaml`. The
    /// others of a model's folder (code, environment files, a pickled program) are not sent. Empty: all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}

/// An environment variable the service reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setting {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: SettingType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub doc: Texts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingType {
    Text,
    Int,
    Float,
    Bool,
}

/// What a parser says of a file, without the value that it found: a key in the wrong place is not to be on a screen or in a log.
/// Where it is, what belongs there and the names of fields stay.
pub fn without_value(e: &impl std::fmt::Display) -> String {
    let e = e.to_string();
    let kinds = [
        "invalid type",
        "invalid value",
        "invalid length",
        "unknown variant",
    ];
    let at = kinds
        .iter()
        .filter_map(|k| e.find(k).map(|i| i + k.len()))
        .min();
    // the last one: what was found can have these words too
    match (at, e.rfind(", expected ")) {
        (Some(i), Some(j)) if i <= j => format!("{}{}", &e[..i], &e[j..]),
        (Some(i), _) => e[..i].to_owned(),
        _ => e,
    }
}

/// `s` as it may be shown: on one line, without control characters, marks that turn the writing direction and
/// characters that show nothing, at most `max` characters. Pages still escape it.
pub fn clean(s: &str, max: usize) -> String {
    let hidden = |c: char| {
        matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{e0000}'..='\u{e0fff}')
    };
    let shown = s
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control() && !hidden(*c));
    shown.collect::<String>().trim().chars().take(max).collect()
}

/// A word of a machine: letters, digits, `.`, `_` and `-`, at most 100.
fn is_word(s: &str) -> bool {
    (1..=100).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn is_env(s: &str) -> bool {
    is_word(s)
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `/page/lines`: absolute, of plain parts, so that it can lead to no other host and out of no folder.
fn is_path(s: &str) -> bool {
    s.len() <= 200
        && s.strip_prefix('/')
            .is_some_and(|r| r.split('/').all(|p| is_word(p) && !matches!(p, "." | "..")))
}

/// `sub/config.yaml`, `*.ckpt`: plain names, one `*` allowed inside each.
fn is_file_pattern(s: &str) -> bool {
    s.len() <= 200
        && s.split('/').all(|p| {
            !matches!(p, "" | "." | "..")
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-*".contains(&b))
                && p.matches('*').count() <= 1
        })
}

fn no_other_brace(s: &str) -> bool {
    !s.replace(PATH_PLACEHOLDER, "").contains(['{', '}'])
}

fn texts(field: &str, t: &mut Texts) -> Result<(), DescribeError> {
    for (lang, s) in t {
        if lang.len() != 2 || !lang.bytes().all(|b| b.is_ascii_lowercase()) {
            return Err(bad(field, "the languages are two letters, as in `en`"));
        }
        *s = clean(s, MAX_TEXT);
    }
    Ok(())
}

impl ServiceDescription {
    pub fn from_label(label: &str) -> Result<Self, DescribeError> {
        #[derive(Deserialize)]
        struct Schema {
            schema: u32,
        }
        if label.len() > MAX_LABEL {
            return Err(bad("description", "longer than 16 KiB"));
        }
        // the number first: the rest of a newer form may be anything
        let s: Schema = parse(label)?;
        if s.schema > DESCRIPTION_SCHEMA {
            return Err(bad(
                "schema",
                format!(
                    "{} is newer than this program reads ({DESCRIPTION_SCHEMA})",
                    s.schema
                ),
            ));
        }
        let mut d: Self = parse(label)?;
        d.check()?;
        Ok(d)
    }

    fn check(&mut self) -> Result<(), DescribeError> {
        const WORD: &str = "letters, digits, `.`, `_` and `-` only";
        const PATH: &str = "an absolute path of plain names, as in `/page`";
        if !is_word(&self.version) {
            return Err(bad("version", WORD));
        }
        texts("title", &mut self.title)?;
        if self.path.as_deref().is_some_and(|p| !is_path(p)) {
            return Err(bad("path", PATH));
        }
        if !is_path(&self.health) {
            return Err(bad("health", PATH));
        }
        for (field, ports) in [("inputs", &self.inputs), ("outputs", &self.outputs)] {
            if !ports.iter().all(|(n, t)| is_word(n) && is_word(t)) {
                return Err(bad(field, WORD));
            }
        }
        match &self.memory {
            Memory {
                cpu: None,
                gpu: None,
            } => return Err(bad("memory", "says neither `cpu` nor `gpu`")),
            Memory { gpu: Some(g), .. } if g.gpu_mib == 0 => {
                return Err(bad("memory.gpu.gpu_mib", "must be above 0"));
            }
            _ => {}
        }
        if let Some(m) = &self.model {
            for (field, words, empty) in [
                ("model.tasks", &m.tasks, false),
                ("model.formats", &m.formats, false),
                ("model.architectures", &m.architectures, true),
            ] {
                if words.is_empty() && !empty {
                    return Err(bad(field, "names none"));
                }
                if !words.iter().all(|w| is_word(w)) {
                    return Err(bad(field, WORD));
                }
            }
            if !is_path(&m.path) {
                return Err(bad("model.path", PATH));
            }
            if !m.files.iter().all(|f| is_file_pattern(f)) {
                return Err(bad(
                    "model.files",
                    "paths of plain names, with one `*` in a name for letters within it",
                ));
            }
            const BRACE: &str = "the only placeholder is `{path}`";
            if !m.args.iter().all(|a| no_other_brace(a)) {
                return Err(bad("model.args", BRACE));
            }
            if !m.env.values().all(|v| no_other_brace(v)) {
                return Err(bad("model.env", BRACE));
            }
            if !m.env.keys().all(|k| is_env(k)) {
                return Err(bad("model.env", "not a variable's name"));
            }
        }
        for (i, s) in self.settings.iter_mut().enumerate() {
            if !is_env(&s.name) {
                return Err(bad(format!("settings[{i}].name"), "not a variable's name"));
            }
            s.default = s.default.as_deref().map(|d| clean(d, MAX_TEXT));
            texts(&format!("settings[{i}].doc"), &mut s.doc)?;
        }
        Ok(())
    }
}

fn parse<T: serde::de::DeserializeOwned>(label: &str) -> Result<T, DescribeError> {
    let mut text = serde_json::Deserializer::from_str(label);
    let read = serde_path_to_error::deserialize(&mut text).map_err(|e| {
        let at = e.path().to_string();
        let field = if at == "." { "description".into() } else { at };
        // both can quote the label
        bad(clean(&field, 100), clean(&e.inner().to_string(), 200))
    })?;
    match text.end() {
        Ok(()) => Ok(read),
        Err(_) => Err(bad("description", "something follows its last bracket")),
    }
}

/// What an image says about itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Described {
    Yes(Box<ServiceDescription>),
    No,
    /// It says something that cannot be used, and why not.
    Bad(String),
}

/// Reads an image's labels. An image with one of the deployer's own labels is refused: its containers would take it over.
pub fn describe_labels(labels: &BTreeMap<String, String>) -> Described {
    let own = [
        LABEL_DEPLOYMENT,
        LABEL_FLEET,
        LABEL_SPEC_HASH,
        LABEL_STARTED_BY,
    ];
    if let Some(l) = own.into_iter().find(|l| labels.contains_key(*l)) {
        return Described::Bad(format!("carries the label {l}, which only a container may"));
    }
    match labels
        .get(LABEL_SERVICE)
        .map(|l| ServiceDescription::from_label(l))
    {
        None => Described::No,
        Some(Ok(d)) => Described::Yes(Box::new(d)),
        Some(Err(e)) => Described::Bad(e.to_string()),
    }
}
