use std::collections::BTreeMap;
use std::net::IpAddr;
use std::num::NonZeroU32;

use nutype::nutype;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::Closed;
use crate::config::ConfigError;

fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    let ok =
        |c: char, dash: bool| c.is_ascii_lowercase() || c.is_ascii_digit() || (dash && c == '-');
    s.len() <= 63 && chars.next().is_some_and(|c| ok(c, false)) && chars.all(|c| ok(c, true))
}

#[nutype(
    validate(greater_or_equal = 1024),
    derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        Eq,
        Hash,
        PartialOrd,
        Ord,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct Port(u16);

#[nutype(validate(finite, predicate = |v| *v > 0.0 && *v <= 1.0), derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Display, AsRef, Serialize, Deserialize))]
pub struct GpuFraction(f32);

#[nutype(
    validate(greater_or_equal = 1),
    derive(
        Debug,
        Clone,
        Copy,
        PartialEq,
        Eq,
        Hash,
        PartialOrd,
        Ord,
        Display,
        AsRef,
        Serialize,
        Deserialize
    )
)]
pub struct MaxModelLen(u32);

#[nutype(sanitize(trim), validate(predicate = |s| !s.is_empty() && !s.contains(char::is_whitespace)), derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Display, AsRef, Serialize, Deserialize))]
pub struct ModelId(String);

#[nutype(validate(predicate = |s| valid_name(s)), derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Display, AsRef, Serialize, Deserialize))]
pub struct DeploymentName(String);

#[nutype(validate(predicate = |s| valid_name(s)), derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Display, AsRef, Serialize, Deserialize))]
pub struct HostName(String);

#[nutype(sanitize(trim), validate(predicate = |s| !s.is_empty() && !s.contains(char::is_whitespace)), derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Display, AsRef, Serialize, Deserialize))]
pub struct ImageRef(String);

/// An address a service may listen on: loopback, RFC1918 or IPv6 unique-local.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "IpAddr", into = "IpAddr")]
pub struct BindAddr(IpAddr);

impl BindAddr {
    pub fn new(ip: IpAddr) -> Result<Self, ConfigError> {
        let ok = match ip {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
            IpAddr::V6(v6) => v6.is_loopback() || v6.segments()[0] & 0xfe00 == 0xfc00,
        };
        if ok {
            Ok(Self(ip))
        } else {
            Err(ConfigError::BindNotPrivate(ip))
        }
    }

    pub fn ip(&self) -> IpAddr {
        self.0
    }
}

impl TryFrom<IpAddr> for BindAddr {
    type Error = ConfigError;
    fn try_from(ip: IpAddr) -> Result<Self, ConfigError> {
        Self::new(ip)
    }
}

impl From<BindAddr> for IpAddr {
    fn from(b: BindAddr) -> IpAddr {
        b.0
    }
}

/// The services this program knows by itself.
const KNOWN: [(&str, ServiceKind); 6] = [
    ("vllm", ServiceKind::Vllm),
    ("pero", ServiceKind::Pero),
    ("layout", ServiceKind::Layout),
    ("tatr", ServiceKind::Tatr),
    ("kraken", ServiceKind::Kraken),
    ("gridsep", ServiceKind::Gridsep),
];

/// The service this program knows that `name` was perhaps meant to be: `perro` is one letter from `pero`.
pub fn near(name: &str) -> Option<&'static str> {
    let far = |known: &str| {
        let known: Vec<char> = known.chars().collect();
        // how many letters are to be changed, put in or left out
        let mut row: Vec<usize> = (0..=known.len()).collect();
        for (i, a) in name.chars().take(64).enumerate() {
            let mut before = std::mem::replace(&mut row[0], i + 1);
            for (j, b) in known.iter().enumerate() {
                let new = (before + usize::from(a != *b)).min(row[j].min(row[j + 1]) + 1);
                before = std::mem::replace(&mut row[j + 1], new);
            }
        }
        row[known.len()]
    };
    let all = KNOWN.iter().map(|(k, _)| (far(k), *k));
    all.min()
        .filter(|(n, _)| (1..=2).contains(n))
        .map(|(_, k)| k)
}

/// The most characters of a service's name: with `-<replica>` behind it, it is a deployment's name.
pub const MAX_SERVICE_NAME: usize = 58;

/// Words of small letters and digits with single dashes between them, the first letter of all a letter. Not one that this program
/// knows by itself, so that each service has one form only, and none that begins with `vllm-`: so are the deployments of vLLM's
/// models called.
fn is_service_name(n: &str) -> bool {
    let word = |w: &str| {
        !w.is_empty()
            && w.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    n.len() <= MAX_SERVICE_NAME
        && n.starts_with(|c: char| c.is_ascii_lowercase())
        && n.split('-').all(word)
        && !n.starts_with("vllm-")
        && !KNOWN.iter().any(|(k, _)| *k == n)
}

/// The name of a service that this program does not know by itself: the catalogue, or its image, says what it is.
#[nutype(validate(predicate = |n| is_service_name(n)), derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Display, AsRef, Serialize, Deserialize))]
pub struct ServiceName(String);

/// Which service: one that this program knows by itself, or any other by its name. Written as the plain name everywhere, in files
/// and on the wire.
///
/// **Everything behind `/svc` is pure computing:** input in, answer out, nothing stored, nothing sent on (vLLM, layout, PERO, kraken,
/// gridsep). Uploads, results and billing are the gateway's own. The control relies on it: while an update of a node lets the old and
/// the new node share the calls, a call that failed on the new one before any byte of its answer went to the caller is sent again
/// through the old one, once, also when its whole body was sent. A new kind of service that has side effects must not be added here
/// without changing that.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ServiceKind {
    Vllm,
    Pero,
    Layout,
    Tatr,
    Kraken,
    Gridsep,
    Named(ServiceName),
}

impl ServiceKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Vllm => "vllm",
            Self::Pero => "pero",
            Self::Layout => "layout",
            Self::Tatr => "tatr",
            Self::Kraken => "kraken",
            Self::Gridsep => "gridsep",
            Self::Named(n) => n.as_ref(),
        }
    }
}

impl std::fmt::Display for ServiceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{0:?} is no service's name: small letters and digits with single dashes between them, at most {MAX_SERVICE_NAME}, and not `vllm-...`"
)]
pub struct NoServiceName(pub String);

impl std::str::FromStr for ServiceKind {
    type Err = NoServiceName;
    fn from_str(s: &str) -> Result<Self, NoServiceName> {
        if let Some((_, k)) = KNOWN.iter().find(|(n, _)| *n == s) {
            return Ok(k.clone());
        }
        let n = ServiceName::try_new(s).map_err(|_| {
            // it comes from a file or from outside
            NoServiceName(s.chars().filter(|c| !c.is_control()).take(80).collect())
        })?;
        Ok(Self::Named(n))
    }
}

impl TryFrom<String> for ServiceKind {
    type Error = NoServiceName;
    fn try_from(s: String) -> Result<Self, NoServiceName> {
        s.parse()
    }
}

impl From<ServiceKind> for String {
    fn from(k: ServiceKind) -> String {
        k.as_str().to_owned()
    }
}

fn default_max_num_seqs() -> u32 {
    256
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VllmSettings {
    pub model: ModelId,
    /// Where the weights load from when it is not the model id (a mounted path): vLLM gets `--model <path> --served-model-name <id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_path: Option<String>,
    pub max_model_len: MaxModelLen,
    pub gpu_memory_utilization: GpuFraction,
    #[serde(default = "default_max_num_seqs")]
    pub max_num_seqs: u32,
    #[serde(default)]
    pub max_num_batched_tokens: Option<u32>,
    #[serde(default)]
    pub limit_mm_per_prompt: BTreeMap<String, u32>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub mounts: Vec<Mount>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub host_path: String,
    pub container_path: String,
    #[serde(default = "default_true")]
    pub read_only: bool,
    /// Nothing in it is worth keeping: each container gets an empty folder of its own below it, called by its digits, and the
    /// folder goes with the container. So two containers of the service can run side by side.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scratch: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSettings {
    pub gpu_memory_mib: u32,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub model: Option<ModelId>,
    /// For what runs or handles code that people write; its walls are the deployer's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<Closed>,
}

/// Which variant applies follows from `Deployment::service`; `from_yaml` checks they agree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Settings {
    Vllm(VllmSettings),
    Service(ServiceSettings),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    pub host: HostName,
    pub gpu: u32,
    pub port: Port,
    pub bind: BindAddr,
    /// Placed on a card-less host: no device request, `gpu` is a dummy 0.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cpu_only: bool,
}

impl Placement {
    /// Where the service answers.
    pub fn url(&self) -> Url {
        let addr = std::net::SocketAddr::new(self.bind.ip(), self.port.into_inner());
        Url::parse(&format!("http://{addr}")).expect("socket address makes a valid url")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKind {
    AlwaysOn,
    OnDemand,
}

/// Written as `always_on`, or as `{kind: on_demand, idle_stop_minutes: 30}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "PolicyRepr")]
pub struct Policy {
    pub kind: PolicyKind,
    pub idle_stop_minutes: Option<NonZeroU32>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PolicyRepr {
    Kind(PolicyKind),
    Full(PolicyFull),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFull {
    kind: PolicyKind,
    idle_stop_minutes: Option<NonZeroU32>,
}

impl TryFrom<PolicyRepr> for Policy {
    type Error = ConfigError;
    fn try_from(r: PolicyRepr) -> Result<Self, ConfigError> {
        let (kind, idle_stop_minutes) = match r {
            PolicyRepr::Kind(kind) => (kind, None),
            PolicyRepr::Full(f) => (f.kind, f.idle_stop_minutes),
        };
        if kind == PolicyKind::AlwaysOn && idle_stop_minutes.is_some() {
            return Err(ConfigError::IdleStopNeedsOnDemand);
        }
        Ok(Self {
            kind,
            idle_stop_minutes,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deployment {
    pub name: DeploymentName,
    pub service: ServiceKind,
    pub image: ImageRef,
    pub settings: Settings,
    pub placement: Placement,
    pub policy: Policy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum HostSpec {
    Local,
    Agent {
        url: Url,
        key_env: String,
    },
    /// Reached through the control gateway; the gateway builds no host for it.
    Node,
}
