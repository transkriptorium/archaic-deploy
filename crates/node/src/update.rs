//! A node that updates itself: it starts a second node from the new image beside itself, the new one proves that it works while
//! the old one serves, and the charge (see `charge`) passes from one to the other. docs/node-self-update.md has the design.
//!
//! Who writes `update.json` is always the one in charge, or the one that took the charge back: the record is the folder's.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use archaic_deploy_core::{ContainerId, ContainerRuntime};
use archaic_deploy_docker::{DockerRuntime, OwnContainer};
use archaic_deploy_fleet::wire::{UpdateCommand, UpdateDone, UpdateNow, UpdateReport, UpdateStep};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;

use crate::charge::Charge;
use crate::routes::Fail;
use crate::run::Ctx;
use crate::state::write_apart;

/// The format of what a node keeps in its state folder. A new node whose format is another one is not a self-update: the way back
/// would read what it cannot.
pub const STATE_FORMAT: u32 = 1;
pub const RECORD: &str = "update.json";
const FORMAT_FILE: &str = "format";
/// The label of a node container that was made by an update, with the id of the one it follows.
pub const LABEL_SUCCESSOR_OF: &str = "archaic-deploy.node-successor-of";
/// The exit code of a node that leaves the charge to a fresh start of itself.
pub const EXIT_RESTART: i32 = 75;
/// The exit code of a new node that must not run: it is older, or it changes the state format.
pub const EXIT_REFUSED: i32 = 2;

/// What the old node tells the new one by its container's environment.
pub const ENV_SUCCESSOR_OF: &str = "ARCHAIC_NODE_SUCCESSOR_OF";
pub const ENV_PREDECESSOR_VERSION: &str = "ARCHAIC_NODE_PREDECESSOR_VERSION";
pub const ENV_PREDECESSOR_FORMAT: &str = "ARCHAIC_NODE_PREDECESSOR_FORMAT";
pub const ENV_ALLOW_OLDER: &str = "ARCHAIC_NODE_ALLOW_OLDER";

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The node's own settings for updating itself; nothing the control sends changes them.
#[derive(Clone)]
pub struct UpdateCfg {
    pub docker: Arc<DockerRuntime>,
    /// The one registry (`host[:port]`) an image may come from: the node's `--allow-registry`.
    pub registry: String,
    /// The one repository on it that this node may be replaced from.
    pub repository: String,
    /// The longest the pause lasts: from the control's go to the new node having the charge.
    pub accept: Duration,
    /// How long it has to take the charge once the old one gave it up.
    pub take: Duration,
    /// The longest that the old node waits for the calls that run through it.
    pub calls: Duration,
    /// How long the new node has to stay up in charge before the old one is stopped.
    pub prove: Duration,
    pub pull: Duration,
}

impl UpdateCfg {
    pub fn new(docker: Arc<DockerRuntime>, registry: String, repository: String) -> UpdateCfg {
        let secs = Duration::from_secs;
        UpdateCfg {
            docker,
            registry,
            repository,
            accept: secs(120),
            take: secs(60),
            calls: secs(600),
            prove: secs(60),
            pull: secs(1800),
        }
    }
}

/// Whose fault a failed update is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The image's: its container was made and did not work. Not tried again unless asked.
    Image,
    /// Before the pause began (the pull, the wait for the control): nobody's, and the control may ask again by itself.
    Before,
    /// After the pause began, but not the image's (no room to make the container): the control does not begin another pause by itself.
    Other,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    attempt: Option<Attempt>,
    last: Option<UpdateDone>,
    /// Images that were made and failed: not tried again unless somebody says so.
    failed: Vec<String>,
    /// A node container that an update left stopped, kept until the next one.
    stopped: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Attempt {
    image: String,
    /// The new node's container, once it is made.
    container: Option<String>,
    /// The container of the node that made it.
    previous: String,
    /// What the new node shows to prove that this old node made it for this handover.
    token: String,
    /// The attempt's name, not secret: the old node reports it, the new one brings it back.
    #[serde(default)]
    id: String,
    step: StepOf,
    /// Unix seconds: when this step began.
    since: u64,
    /// Unix seconds: when the pause began (the control said go); 0 before.
    #[serde(default)]
    paused: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StepOf {
    Pulling,
    Pausing,
    Starting,
    HandingOver,
    Proving,
}

impl From<StepOf> for UpdateStep {
    fn from(s: StepOf) -> UpdateStep {
        match s {
            StepOf::Pulling => UpdateStep::Pulling,
            StepOf::Pausing => UpdateStep::Pausing,
            StepOf::Starting => UpdateStep::Starting,
            StepOf::HandingOver => UpdateStep::HandingOver,
            StepOf::Proving => UpdateStep::Proving,
        }
    }
}

fn token() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the system has random numbers");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unix_now() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| d.as_secs())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refuse(s: StatusCode, code: &'static str, why: impl Into<String>) -> Fail {
    Fail(s, code, why.into())
}

/// `(registry, repository, digest)` of `registry/repository@sha256:<64 hex>`; only by digest.
fn parse(image: &str) -> Result<(&str, &str, &str), Fail> {
    let bad = |c, w: &str| refuse(StatusCode::UNPROCESSABLE_ENTITY, c, format!("{image}: {w}"));
    let (name, digest) = image.split_once('@').ok_or_else(|| {
        bad(
            "not_by_digest",
            "an update names its image by digest, `@sha256:...`",
        )
    })?;
    let hex = digest.strip_prefix("sha256:").unwrap_or_default();
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(bad("not_by_digest", "that is no sha256 digest"));
    }
    let (registry, repository) = name
        .split_once('/')
        .ok_or_else(|| bad("other_registry", "no registry in the name"))?;
    if repository.contains(':') || repository.is_empty() {
        return Err(bad("other_repository", "the name holds a tag or is empty"));
    }
    Ok((registry, repository, digest))
}

/// The numbers of `1.2.3`, for comparing; whatever follows a number is dropped.
fn numbers(v: &str) -> Vec<u64> {
    let n = |p: &str| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .unwrap_or(0)
    };
    v.split('.').map(n).collect()
}

/// Whether version `a` is older than `b`.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

pub fn older(a: &str, b: &str) -> bool {
    numbers(a) < numbers(b)
}

/// The repository of an image name made with `registry`, or `None` when it is from another one.
pub fn repository_of(image: &str, registry: &str) -> Option<String> {
    let rest = image.strip_prefix(registry)?.strip_prefix('/')?;
    let name = rest.split('@').next()?;
    // a tag is after the last slash
    let (path, last) = name.rsplit_once('/').unwrap_or(("", name));
    let last = last.split(':').next()?;
    Some(if path.is_empty() {
        last.into()
    } else {
        format!("{path}/{last}")
    })
}

/// What a node is in an update that is not finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// No update, or one that has nothing to do with it.
    None,
    /// The node that is being replaced.
    Old,
    /// The node that replaces another.
    New,
    /// An update names another node as the old one and has no new one yet: the record is being written.
    Unknown,
}

pub struct Updater {
    dir: PathBuf,
    pub(crate) charge: Arc<Charge>,
    cfg: Option<UpdateCfg>,
    own: Option<OwnContainer>,
    /// Why it does not update itself, when it does not.
    off: Option<String>,
    rec: Mutex<Record>,
    /// Whoever writes the record holds this, so that the last state is the last one written.
    file: tokio::sync::Mutex<()>,
    /// The charge is given up: nothing here acts on the machine or the folder.
    quiet: AtomicBool,
    /// The old node ended its calls: the tunnel closes and the node leaves `run`.
    pub(crate) retire: Notify,
    /// The control says that the pause is on.
    go: Notify,
    /// When, in this run, the pause began: a clock that does not jump.
    went: Mutex<Option<Instant>>,
}

impl Updater {
    pub fn new(
        dir: &Path,
        charge: Arc<Charge>,
        cfg: Option<UpdateCfg>,
        own: Option<OwnContainer>,
        off: Option<String>,
    ) -> Arc<Updater> {
        let rec = std::fs::read(dir.join(RECORD))
            .ok()
            .and_then(|b| {
                serde_json::from_slice(&b)
                    .inspect_err(|e| eprintln!("{RECORD}: {e}"))
                    .ok()
            })
            .unwrap_or_default();
        Arc::new(Updater {
            dir: dir.into(),
            charge,
            off: off.or_else(|| cfg.is_none().then(|| "not set up here".to_string())),
            cfg,
            own,
            rec: Mutex::new(rec),
            file: Default::default(),
            quiet: AtomicBool::new(false),
            retire: Notify::new(),
            go: Notify::new(),
            went: Mutex::new(None),
        })
    }

    /// A node that does not update itself.
    /// Docker restarts this container whenever it ends.
    pub fn restarts(&self) -> bool {
        self.own.as_ref().is_some_and(|o| o.restarts)
    }

    pub fn own_id(&self) -> Option<&str> {
        self.own.as_ref().map(|o| o.id.as_str())
    }

    pub fn off(dir: &Path, why: &str) -> Arc<Updater> {
        Updater::new(
            dir,
            Arc::new(Charge::new(dir)),
            None,
            None,
            Some(why.into()),
        )
    }

    /// Whether this node acts on the machine and the folder.
    pub(crate) fn in_charge(&self) -> bool {
        !self.quiet.load(Ordering::SeqCst)
    }

    /// Reads the record again: another node wrote it.
    pub fn reload(&self) {
        let read = std::fs::read(self.dir.join(RECORD));
        if let Some(r) = read.ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            *lock(&self.rec) = r;
        }
    }

    /// What this node is in an update that is not finished.
    pub fn role(&self) -> Role {
        let rec = lock(&self.rec);
        let (Some(a), Some(own)) = (rec.attempt.as_ref(), self.own.as_ref()) else {
            return Role::None;
        };
        match &a.container {
            Some(c) if *c == own.id => Role::New,
            Some(_) if a.previous == own.id => Role::Old,
            None if a.previous != own.id => Role::Unknown,
            _ => Role::None,
        }
    }

    /// The attempt's name and the image it asked for, as the new node brings them to the control.
    pub fn attempt(&self) -> (String, String) {
        let rec = lock(&self.rec);
        let id = rec
            .attempt
            .as_ref()
            .map(|a| a.id.clone())
            .unwrap_or_default();
        let image = rec
            .attempt
            .as_ref()
            .map(|a| a.image.clone())
            .unwrap_or_default();
        (id, image)
    }

    /// What the old node made to prove the new one, read from the folder.
    pub fn token(&self) -> String {
        lock(&self.rec)
            .attempt
            .as_ref()
            .map(|a| a.token.clone())
            .unwrap_or_default()
    }

    /// `POST /node/v1/go`: the control holds new work back, so the pause may begin.
    pub(crate) fn go(&self) -> bool {
        let waiting = lock(&self.rec)
            .attempt
            .as_ref()
            .is_some_and(|a| a.step == StepOf::Pausing);
        if waiting {
            self.go.notify_one();
        }
        waiting
    }

    /// The pause is on: from the second container being made until the new node has the charge.
    pub(crate) fn paused(&self) -> bool {
        let rec = lock(&self.rec);
        let on = |a: &Attempt| matches!(a.step, StepOf::Starting | StepOf::HandingOver);
        rec.attempt.as_ref().is_some_and(on) && self.in_charge_or_old(&rec)
    }

    fn in_charge_or_old(&self, rec: &Record) -> bool {
        // the old node only: the new one is not the one that is held
        let own = self.own.as_ref().map(|o| o.id.as_str());
        rec.attempt
            .as_ref()
            .is_some_and(|a| Some(a.previous.as_str()) == own)
    }

    /// This node is the new one of an update that is not proven yet.
    pub(crate) fn proving(&self) -> bool {
        let (rec, own) = (lock(&self.rec), self.own.as_ref());
        let of = rec.attempt.as_ref().and_then(|a| a.container.as_ref());
        of.is_some() && of == own.map(|o| &o.id)
    }

    /// The old node of an update that is not finished.
    fn successor_of_mine(&self) -> Option<(String, Attempt)> {
        let a = lock(&self.rec).attempt.clone()?;
        let mine = self.own.as_ref().is_some_and(|o| o.id == a.previous);
        a.container.clone().filter(|_| mine).map(|c| (c, a))
    }

    pub(crate) fn report(&self) -> UpdateReport {
        let rec = lock(&self.rec);
        let now = rec.attempt.as_ref().map(|a| UpdateNow {
            image: a.image.clone(),
            step: a.step.into(),
            attempt: a.id.clone(),
            container: a.container.clone(),
            token_hash: Some(a.token.clone())
                .filter(|t| !t.is_empty())
                .map(|t| archaic_deploy_fleet::wire::token_hash(&t)),
        });
        UpdateReport {
            off: self.off.clone(),
            now,
            last: rec.last.clone(),
        }
    }

    /// Changes the record and writes it; `false` when it could not be written (a full disk): what is in memory is then not what is
    /// on disk, and nothing that depends on the record being right is done.
    async fn save(&self, change: impl FnOnce(&mut Record)) -> bool {
        let _one = self.file.lock().await;
        let bytes = {
            let mut rec = lock(&self.rec);
            change(&mut rec);
            serde_json::to_vec_pretty(&*rec).expect("serialises")
        };
        write_apart(&self.dir, RECORD, bytes).await
    }

    /// The attempt ended badly: nothing more is going on. Whether the image is held against, see `Fault`.
    async fn failed(&self, reason: String, fault: Fault) {
        eprintln!("update failed: {reason}");
        let remember = fault == Fault::Image;
        self.save(|r| {
            let Some(a) = r.attempt.take() else { return };
            if remember && !r.failed.contains(&a.image) {
                r.failed.push(a.image.clone());
            }
            r.last = Some(UpdateDone {
                image: a.image,
                ok: false,
                reason: Some(reason),
                transient: fault == Fault::Before,
                at: unix_now(),
            });
        })
        .await;
    }

    /// `POST /node/v1/update`. Everything that can be checked without Docker is, before anything is pulled; then the rest goes on
    /// in the background and the heartbeat tells how far it is.
    pub(crate) async fn begin(
        self: &Arc<Self>,
        ctx: &Arc<Ctx>,
        cmd: UpdateCommand,
    ) -> Result<(), Fail> {
        use StatusCode as S;
        let (Some(cfg), Some(own)) = (self.cfg.clone(), self.own.clone()) else {
            let why = self.off.clone().unwrap_or_default();
            return Err(refuse(
                S::FORBIDDEN,
                "updates_off",
                format!("this node does not update itself: {why}"),
            ));
        };
        if let Some(why) = &self.off {
            return Err(refuse(
                S::FORBIDDEN,
                "updates_off",
                format!("this node does not update itself: {why}"),
            ));
        }
        let (registry, repository, _) = parse(&cmd.image)?;
        if registry != cfg.registry {
            let why = format!(
                "{} is not the registry this node allows ({})",
                cmd.image, cfg.registry
            );
            return Err(refuse(S::UNPROCESSABLE_ENTITY, "other_registry", why));
        }
        if repository != cfg.repository {
            let why = format!(
                "{} is not the repository this node allows ({})",
                cmd.image, cfg.repository
            );
            return Err(refuse(S::UNPROCESSABLE_ENTITY, "other_repository", why));
        }
        if let Some(v) = cmd
            .version
            .as_deref()
            .filter(|v| older(v, VERSION) && !cmd.allow_older)
        {
            let why = format!(
                "version {v} is older than the running {VERSION}, and nobody said that is wanted"
            );
            return Err(refuse(S::UNPROCESSABLE_ENTITY, "older", why));
        }
        if own.image == cmd.image {
            return Err(refuse(
                S::CONFLICT,
                "same_image",
                "this node runs that image already",
            ));
        }
        {
            let rec = lock(&self.rec);
            if rec.attempt.is_some() || !self.in_charge() {
                return Err(refuse(
                    S::CONFLICT,
                    "updating",
                    "an update is going on already",
                ));
            }
            if rec.failed.contains(&cmd.image) && !cmd.retry {
                let why = "that image was made here and failed before; `retry` tries it again";
                return Err(refuse(S::CONFLICT, "failed_before", why));
            }
        }
        // never beside a plan that is being applied: this is looked at again when the old node gives up its charge
        match ctx.node.hold().await {
            Some(_) => {}
            None => return Err(refuse(S::CONFLICT, "applying", "a plan phase is running")),
        }
        let image = cmd.image.clone();
        self.save(|r| {
            r.attempt = Some(Attempt {
                image: image.clone(),
                container: None,
                previous: own.id.clone(),
                token: token(),
                id: token(),
                step: StepOf::Pulling,
                since: unix_now(),
                paused: 0,
            });
            if cmd.retry {
                r.failed.retain(|f| *f != image);
            }
        })
        .await;
        let (me, ctx) = (self.clone(), ctx.clone());
        tokio::spawn(async move { me.make(ctx, cfg, own, cmd).await });
        Ok(())
    }

    /// Pulls the image, makes the new node and watches it until it is accepted or given up on.
    async fn make(
        self: Arc<Self>,
        ctx: Arc<Ctx>,
        cfg: UpdateCfg,
        own: OwnContainer,
        cmd: UpdateCommand,
    ) {
        let image = cmd.image.clone();
        let docker = cfg.docker.clone();
        let pulled = tokio::time::timeout(cfg.pull, ContainerRuntime::pull(&*docker, &image)).await;
        match pulled {
            Err(_) => {
                return self
                    .failed(
                        "the image was not pulled within the time for it".into(),
                        Fault::Before,
                    )
                    .await;
            }
            Ok(Err(e)) => {
                return self
                    .failed(format!("the image was not pulled: {e}"), Fault::Before)
                    .await;
            }
            Ok(Ok(())) => {}
        }
        // an image that cannot follow another node (it is from before this, or it is not the version named) is refused before anything
        // is made: it would take the charge without lock, token or acceptance
        if let Err(why) = image_may_follow(&cfg, &image, cmd.version.as_deref()).await {
            return self.failed(why, Fault::Image).await;
        }
        // The pause begins here, and not before the pull, which can take minutes and disturbs nobody. No plan phase is running (one
        // that began meanwhile is waited for), and the control holds new work back: it says go.
        self.save(|r| {
            if let Some(a) = r.attempt.as_mut() {
                a.step = StepOf::Pausing;
            }
        })
        .await;
        let busy_until = Instant::now() + Duration::from_secs(1800);
        while ctx.node.hold().await.is_none() {
            if Instant::now() > busy_until {
                let why = "a plan phase kept the node busy".to_string();
                return self.failed(why, Fault::Before).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let waited = tokio::time::timeout(Duration::from_secs(60), self.go.notified()).await;
        if waited.is_err() {
            let why = "the control did not say that the pause is on".to_string();
            return self.failed(why, Fault::Before).await;
        }
        self.save(|r| {
            if let Some(a) = r.attempt.as_mut() {
                a.step = StepOf::Starting;
                a.since = unix_now();
                a.paused = a.since;
            }
        })
        .await;
        *lock(&self.went) = Some(Instant::now());
        // the one stopped node of the update before this one goes now
        let old = self.rec_stopped();
        if let Some(old) = old {
            let _ = docker.remove_container(&old).await;
            self.save(|r| r.stopped = None).await;
        }
        let name = successor_name(&own.name, &image);
        let mut env = vec![
            (ENV_SUCCESSOR_OF.to_string(), own.id.clone()),
            (ENV_PREDECESSOR_VERSION.to_string(), VERSION.to_string()),
            (ENV_PREDECESSOR_FORMAT.to_string(), STATE_FORMAT.to_string()),
        ];
        if cmd.allow_older {
            env.push((ENV_ALLOW_OLDER.to_string(), "1".to_string()));
        }
        let labels = [(LABEL_SUCCESSOR_OF.to_string(), own.id.clone())];
        // a container of that name left by an earlier try
        let _ = docker.remove_container(&name).await;
        let id = match docker
            .start_beside(&own.id, &image, &name, &env, &labels, &FORGET)
            .await
        {
            Ok(id) => id,
            Err((e, made)) => {
                // not made at all (no room, Docker refused): not the image's fault
                let why = format!("the new node did not start: {e}");
                return self
                    .failed(why, if made { Fault::Image } else { Fault::Other })
                    .await;
            }
        };
        self.save(|r| {
            if let Some(a) = r.attempt.as_mut() {
                a.container = Some(id.clone());
            }
        })
        .await;
        eprintln!("update: {name} ({id}) started from {image}; waiting to be accepted");
        self.watch_starting(&cfg, &id).await;
    }

    fn rec_stopped(&self) -> Option<String> {
        lock(&self.rec).stopped.clone()
    }

    /// Until the control asked for the handover (the record's step moved on), the new node ended, or the time ran out.
    async fn watch_starting(&self, cfg: &UpdateCfg, id: &str) {
        // what is left is worked out once from the record (it may have been written before a restart), and counted by a clock that
        // does not jump
        let since = lock(&self.rec).attempt.as_ref().map_or(0, |a| a.since);
        let left = (since + cfg.accept.as_secs()).saturating_sub(unix_now());
        let deadline = Instant::now() + Duration::from_secs(left);
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if lock(&self.rec)
                .attempt
                .as_ref()
                .is_none_or(|a| a.step != StepOf::Starting)
            {
                return;
            }
            if let Some(why) = self.ended(cfg, id).await {
                let _ = cfg.docker.remove_container(id).await;
                return self.failed(why, Fault::Image).await;
            }
            if Instant::now() > deadline {
                let _ = cfg.docker.remove_container(id).await;
                let why = format!(
                    "the new node was not accepted by the control within {} s",
                    cfg.accept.as_secs()
                );
                return self.failed(why, Fault::Image).await;
            }
        }
    }

    /// Why the new node's container is not running, with the end of what it said; `None` when it runs and has not been restarted.
    async fn ended(&self, cfg: &UpdateCfg, id: &str) -> Option<String> {
        let state = cfg.docker.alive(id).await;
        let why = match state {
            // Docker not answering is no word about the new node
            Err(_) => return None,
            Ok(None) => "the new node's container is gone".to_string(),
            Ok(Some(a)) if a.running && a.restarts == 0 => return None,
            Ok(Some(a)) if a.restarts > 0 => format!(
                "the new node ended and Docker restarted it (exit code {})",
                a.exit_code
            ),
            Ok(Some(a)) if a.error.is_empty() => {
                format!("the new node ended (exit code {})", a.exit_code)
            }
            Ok(Some(a)) => format!(
                "the new node ended (exit code {}): {}",
                a.exit_code, a.error
            ),
        };
        let tail = ContainerRuntime::logs(&*cfg.docker, &ContainerId(id.into()), 3)
            .await
            .unwrap_or_default();
        // only what the program wrote, a line at a time, clipped and cleaned
        let tail: Vec<String> = tail
            .iter()
            .map(|l| archaic_deploy_core::clean(l, 200))
            .collect();
        Some(match tail.is_empty() {
            true => why,
            false => format!("{why}; it said: {}", tail.join(" / ")),
        })
    }

    /// `POST /node/v1/abort`: the control found the new node wanting while both answer calls: it is removed and the old node goes on.
    pub(crate) async fn abort(self: &Arc<Self>, why: String) -> Result<(), Fail> {
        let wrong = || {
            refuse(
                StatusCode::CONFLICT,
                "no_update",
                "no new node waits to be accepted",
            )
        };
        let (Some(cfg), Some((id, a))) = (self.cfg.clone(), self.successor_of_mine()) else {
            return Err(wrong());
        };
        if a.step != StepOf::Starting {
            return Err(wrong());
        }
        let _ = cfg.docker.remove_container(&id).await;
        self.failed(
            format!("the control sent the new node away: {why}"),
            Fault::Image,
        )
        .await;
        Ok(())
    }

    /// `POST /node/v1/handover`: the control accepted the new node. This one stops acting, gives the charge up and goes on with the
    /// calls that run through it only; the new node takes the charge.
    pub(crate) async fn hand_over(
        self: &Arc<Self>,
        ctx: &Arc<Ctx>,
        given: &str,
    ) -> Result<(), Fail> {
        let wrong = || {
            refuse(
                StatusCode::CONFLICT,
                "no_update",
                "no new node waits to take over",
            )
        };
        let (Some(cfg), Some((id, a))) = (self.cfg.clone(), self.successor_of_mine()) else {
            return Err(wrong());
        };
        if a.step != StepOf::Starting {
            return Err(wrong());
        }
        // time passing proves nothing: only the token that the new node brought, which only this node made
        if a.token.is_empty() || !same(given, &a.token) {
            return Err(refuse(
                StatusCode::FORBIDDEN,
                "wrong_token",
                "that is not the new node this node made",
            ));
        }
        if self.ended(&cfg, &id).await.is_some() {
            return Err(refuse(
                StatusCode::CONFLICT,
                "no_update",
                "the new node does not run",
            ));
        }
        let (tx, rx) = oneshot::channel();
        tokio::spawn(self.clone().give_up(ctx.clone(), cfg, id, tx));
        rx.await.unwrap_or_else(|_| Err(wrong()))
    }

    async fn give_up(
        self: Arc<Self>,
        ctx: Arc<Ctx>,
        cfg: UpdateCfg,
        id: String,
        told: oneshot::Sender<Result<(), Fail>>,
    ) {
        // Held to the end: no plan phase, no start or stop of a service, and no reconcile pass is going on or comes after.
        let Some(_hold) = ctx.node.hold().await else {
            let busy = refuse(StatusCode::CONFLICT, "applying", "a plan phase is running");
            let _ = told.send(Err(busy));
            return;
        };
        self.quiet.store(true, Ordering::SeqCst);
        self.save(|r| {
            if let Some(a) = r.attempt.as_mut() {
                a.step = StepOf::HandingOver;
                a.since = unix_now();
                // used once
                a.token.clear();
            }
        })
        .await;
        self.charge.release();
        let _ = told.send(Ok(()));
        eprintln!("update: the charge is given up to {id}");
        let left = self.pause_left(&cfg).max(Duration::from_secs(10));
        let end = Instant::now() + cfg.take.min(left);
        let taken = loop {
            if self.charge.taken_by_other() {
                break true;
            }
            if Instant::now() >= end {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        if !taken && self.charge.try_take().unwrap_or(false) {
            // nothing was changed by anybody: this node goes on as if nothing had happened
            let _ = cfg.docker.remove_container(&id).await;
            self.quiet.store(false, Ordering::SeqCst);
            let why = format!(
                "the new node did not take the charge within {} s",
                cfg.take.as_secs()
            );
            return self.failed(why, Fault::Image).await;
        }
        let end = Instant::now() + cfg.calls;
        while ctx.node.drain.in_flight() > 0 && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        eprintln!("update: the calls through this node have ended; its tunnel closes");
        self.retire.notify_one();
    }

    /// What is left of the pause.
    fn pause_left(&self, cfg: &UpdateCfg) -> Duration {
        let began = lock(&self.went).as_ref().map(Instant::elapsed);
        let spent = began.unwrap_or_default();
        cfg.accept.saturating_sub(spent)
    }

    /// The new node, in charge: when it has stayed up long enough, the old one is stopped, and kept.
    pub(crate) fn prove(self: &Arc<Self>) {
        let (Some(cfg), Some(own)) = (self.cfg.clone(), self.own.clone()) else {
            return;
        };
        let me = self.clone();
        tokio::spawn(async move {
            let Some(a) = me.rec.lock().ok().and_then(|r| r.attempt.clone()) else {
                return;
            };
            if a.step != StepOf::Proving {
                me.save(|r| {
                    if let Some(a) = r.attempt.as_mut() {
                        a.step = StepOf::Proving;
                        a.since = unix_now();
                    }
                })
                .await;
            }
            let since = lock(&me.rec).attempt.as_ref().map_or(0, |a| a.since);
            let left = (since + cfg.prove.as_secs()).saturating_sub(unix_now());
            tokio::time::sleep(Duration::from_secs(left)).await;
            let written = me
                .save(|r| {
                    let Some(a) = r.attempt.take() else { return };
                    r.stopped = Some(a.previous);
                    r.last = Some(UpdateDone {
                        image: a.image,
                        ok: true,
                        reason: None,
                        transient: false,
                        at: unix_now(),
                    });
                })
                .await;
            // not proven while the record cannot be written: the old node would end on a word that is not there, and a crash of this
            // one would leave nobody
            if !written {
                eprintln!(
                    "update: the record cannot be written; the update is not counted as proven, and the old node is left as it is"
                );
                return;
            }
            // Not stopped from here: it may still carry calls. It ends itself once it has none, and Docker no longer restarts it.
            let _ = cfg.docker.leave(&a.previous, false).await;
            eprintln!(
                "update: {} runs and is in charge; the old node {} ends when its calls are done",
                own.name, a.previous
            );
        });
    }

    /// An old node that gave up its charge, now idle: until the new one has proved itself and left this node to end, which it does
    /// (Docker no longer restarts it). If nobody holds the charge for 30 s in a row, the new node is gone or cannot start, and this
    /// one starts afresh and takes the charge: Docker's restart policy is given back first, so that the exit is a restart. After the
    /// proof the new node is Docker's to restart.
    pub async fn watch_successor(&self) {
        let Some(cfg) = self.cfg.clone() else { return };
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        let mut free = 0u32;
        loop {
            let sleep = tokio::time::sleep(Duration::from_secs(1));
            tokio::select! {
                () = sleep => {}
                Some(_) = async { term.as_mut()?.recv().await } => std::process::exit(0),
            }
            // the new node writes the record now
            let rec = std::fs::read(self.dir.join(RECORD))
                .ok()
                .and_then(|b| serde_json::from_slice::<Record>(&b).ok());
            let stopped = rec.as_ref().and_then(|r| r.stopped.clone());
            if stopped.is_some() && stopped.as_deref() == self.own_id() {
                let _ = cfg
                    .docker
                    .leave(self.own_id().unwrap_or_default(), false)
                    .await;
                eprintln!("update: the new node is proven; this node ends");
                std::process::exit(0);
            }
            // held by the new node: this one idles. Free for long: nobody is in charge.
            match self.charge.taken_by_other() {
                true => free = 0,
                false => free += 1,
            }
            if free >= 30 && self.charge.try_take().unwrap_or(false) {
                self.start_afresh(&cfg).await;
            }
        }
    }

    /// Ends this process so that Docker starts it again, which takes the charge and writes the attempt off: the restart policy is
    /// given back first, as the new node may have taken it away.
    async fn start_afresh(&self, cfg: &UpdateCfg) {
        if let Some(own) = self.own_id() {
            let _ = cfg.docker.keep_restarting(own).await;
        }
        std::process::exit(EXIT_RESTART);
    }

    /// At a start, in charge: an attempt that the record still has. The new node, in charge, goes on proving itself; the old one
    /// goes on supervising a new node that was not accepted yet, and otherwise writes the attempt off.
    pub(crate) async fn recover(self: &Arc<Self>) {
        let Some(cfg) = self.cfg.clone() else { return };
        // A node that this one made and no record names (it died after making it, before noting its id) is no node at all.
        if let Some(own) = self.own_id() {
            let named = lock(&self.rec)
                .attempt
                .as_ref()
                .and_then(|a| a.container.clone());
            let made = cfg
                .docker
                .with_label(LABEL_SUCCESSOR_OF, own)
                .await
                .unwrap_or_default();
            for id in made.into_iter().filter(|id| Some(id) != named.as_ref()) {
                // this node holds the lock, so none of them is the node in charge
                eprintln!("update: removing {id}, made by this node and named by no record");
                let _ = cfg.docker.remove_container(&id).await;
            }
        }
        let Some(a) = lock(&self.rec).attempt.clone() else {
            return;
        };
        if self.own.as_ref().map(|o| o.id.as_str()) == a.container.as_deref() {
            return;
        }
        let Some(id) = a.container.clone() else {
            return self
                .failed(
                    "the node ended while it made the new one".into(),
                    Fault::Before,
                )
                .await;
        };
        match (a.step, self.ended(&cfg, &id).await) {
            (StepOf::Starting, None) => {
                let me = self.clone();
                tokio::spawn(async move { me.watch_starting(&cfg, &id).await });
            }
            (_, why) => {
                let why = why.unwrap_or_else(|| "the update was left by a restart".into());
                let _ = cfg.docker.remove_container(&id).await;
                self.failed(why, Fault::Image).await;
            }
        }
    }
}

/// What the node before it was told, which this one is not to inherit.
const FORGET: [&str; 4] = [
    ENV_SUCCESSOR_OF,
    ENV_PREDECESSOR_VERSION,
    ENV_PREDECESSOR_FORMAT,
    ENV_ALLOW_OLDER,
];

/// The labels that say what an image of a node is: its version, and that it knows to follow another node (the charge, the token).
pub const LABEL_VERSION: &str = "archaic-deploy.node.version";
pub const LABEL_FOLLOWS: &str = "archaic-deploy.node.follows";

/// An image that is made here only when it says that it can follow another node and, when the control names a version, is that one.
async fn image_may_follow(
    cfg: &UpdateCfg,
    image: &str,
    version: Option<&str>,
) -> Result<(), String> {
    let labels = cfg
        .docker
        .image_labels(image)
        .await
        .map_err(|e| format!("the image's labels could not be read: {e}"))?;
    if labels.get(LABEL_FOLLOWS).map(String::as_str) != Some("1") {
        return Err(format!(
            "{image} does not say that it can follow another node ({LABEL_FOLLOWS}): it is from before self-updates, and would take the charge without a lock"
        ));
    }
    match (version, labels.get(LABEL_VERSION)) {
        (_, None) => Err(format!("{image} names no version ({LABEL_VERSION})")),
        (Some(want), Some(has)) if want != has => Err(format!(
            "{image} is version {has}, and the control named {want}"
        )),
        _ => Ok(()),
    }
}

/// The name of the new node's container: the old one's without what an update added, and the start of the digest.
fn successor_name(old: &str, image: &str) -> String {
    let base = match old.rsplit_once('-') {
        Some((b, tail)) if tail.len() == 12 && tail.bytes().all(|c| c.is_ascii_hexdigit()) => b,
        _ => old,
    };
    let digest = image.rsplit_once(':').map_or("", |(_, d)| d);
    format!("{base}-{}", &digest[..12.min(digest.len())])
}

/// What the state folder's `format` says; the file is made at the first start. A node that reads less than the folder holds
/// does not start.
pub fn check_format(dir: &Path) -> Result<(), String> {
    let path = dir.join(FORMAT_FILE);
    let had = match std::fs::read_to_string(&path) {
        Ok(t) => t
            .trim()
            .parse::<u32>()
            .map_err(|e| format!("{}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 1,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if had > STATE_FORMAT {
        return Err(format!(
            "the state folder is of format {had}, and this node (version {VERSION}) reads format {STATE_FORMAT}: a newer node wrote it"
        ));
    }
    crate::state::write_private(dir, FORMAT_FILE, STATE_FORMAT.to_string().as_bytes())
}

/// A new node's own checks before it does anything: not older than the node it follows unless that was said, and the same state
/// format. `Err` is why it must not run.
pub fn successor_checks() -> Result<(), String> {
    checks(VERSION, |k| std::env::var(k).ok().filter(|v| !v.is_empty()))
}

fn checks(version: &str, get: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    if let Some(v) = get(ENV_PREDECESSOR_VERSION)
        && older(version, &v)
        && get(ENV_ALLOW_OLDER).is_none()
    {
        return Err(format!(
            "this node (version {version}) is older than the one it follows ({v}), and nobody said that is wanted"
        ));
    }
    match get(ENV_PREDECESSOR_FORMAT).map(|f| f.parse::<u32>()) {
        Some(Ok(f)) if f != STATE_FORMAT => Err(format!(
            "this node keeps its state in format {STATE_FORMAT}, the one it follows in format {f}: that is not a self-update, and the way back would read what it cannot"
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn images_are_taken_apart_and_only_by_digest() {
        let ok = format!("reg.test:5000/archaic/deploy-node@{DIGEST}");
        assert_eq!(
            parse(&ok).unwrap(),
            ("reg.test:5000", "archaic/deploy-node", DIGEST)
        );
        for bad in [
            "reg.test/archaic/deploy-node:latest".to_string(),
            "reg.test/archaic/deploy-node".to_string(),
            "reg.test/archaic/deploy-node@sha256:abc".to_string(),
            format!("reg.test/archaic/deploy-node:v1@{DIGEST}"),
            format!("deploy-node@{DIGEST}"),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn versions_compare_by_their_numbers() {
        assert!(older("0.8.0", "0.9.0"));
        assert!(older("0.9.0", "0.10.0"));
        assert!(!older("0.9.0", "0.9.0"));
        assert!(!older("1.0.0", "0.9.9"));
        assert!(older("0.9", "0.9.1"));
    }

    #[test]
    fn a_repository_is_read_from_the_name_of_a_container_image() {
        let r = |i: &str, g| repository_of(i, g);
        let digested = format!("reg.test/archaic/deploy-node@{DIGEST}");
        assert_eq!(
            r(&digested, "reg.test").as_deref(),
            Some("archaic/deploy-node")
        );
        assert_eq!(
            r("reg.test:5000/archaic/deploy-node:v0.8.0", "reg.test:5000").as_deref(),
            Some("archaic/deploy-node")
        );
        assert_eq!(r("other.test/archaic/deploy-node:v1", "reg.test"), None);
        assert_eq!(r("sha256:abc", "reg.test"), None);
    }

    #[test]
    fn a_new_node_refuses_to_be_older_or_to_change_the_state_format() {
        fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
            move |k: &str| pairs.iter().find(|p| p.0 == k).map(|p| p.1.to_string())
        }
        let (v, f) = (ENV_PREDECESSOR_VERSION, ENV_PREDECESSOR_FORMAT);
        assert!(checks("0.9.0", env(&[])).is_ok());
        assert!(checks("0.9.0", env(&[(v, "0.9.0")])).is_ok());
        assert!(checks("0.9.1", env(&[(v, "0.9.0")])).is_ok());
        assert!(
            checks("0.8.0", env(&[(v, "0.9.0")]))
                .unwrap_err()
                .contains("older")
        );
        assert!(checks("0.8.0", env(&[(v, "0.9.0"), (ENV_ALLOW_OLDER, "1")])).is_ok());
        assert!(checks("0.9.0", env(&[(f, "1")])).is_ok());
        let both = &[(f, "2")];
        assert!(
            checks("0.9.0", env(both))
                .unwrap_err()
                .contains("state in format")
        );
    }

    #[test]
    fn the_new_container_is_named_by_the_digest_and_never_stacks_names() {
        let img = format!("reg.test/archaic/deploy-node@{DIGEST}");
        let first = successor_name("selfup-node", &img);
        assert_eq!(first, "selfup-node-0123456789ab");
        let other = img.replace("0123", "4567");
        assert_eq!(successor_name(&first, &other), "selfup-node-4567456789ab");
    }
}
