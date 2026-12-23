//! The models that lie on this machine, each in a folder named by its digest. A node keeps one, and so does a control.
//! Both may use the same folder: a model has its real name only once every file of it was checked.
//!
//! In the root: `sha256-<hex>/` is a model and nothing else; `.part-<hex>/` one that is still arriving, with its
//! `manifest.json`, `open/` and `done/`; `.used-<hex>` was last changed when the model was last wanted.

use std::collections::BTreeSet;
use std::fs::Permissions;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::{Duration, SystemTime};

use archaic_deploy_core::{ModelFile, check_model_path, digest_of};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// The most bytes of one part.
pub const MAX_PART: u64 = 64 << 20;
const UNREAD: &str = "how much of the disk is free cannot be told";
const DAY: u64 = 86_400;
/// How long a model that nobody wants is kept.
const KEEP_SECS: u64 = 14 * DAY;
/// And how long it is safe even when its room is needed: what was replaced may still be running.
const SAFE_SECS: u64 = DAY;

/// How long nothing of a part may arrive, and how long all of it may take: whoever sends has the only turn meanwhile.
const STALL: Duration = Duration::from_secs(30);
const PART_TIME: Duration = Duration::from_secs(600);

/// Bytes free on the store's disk; `None` when it cannot be told.
pub type Free = Box<dyn Fn() -> Option<u64> + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// `free` is without what other models that are arriving were promised.
    #[error(
        "no room: {needs} bytes are needed, {free} are free and {keeps} of them must stay free"
    )]
    NoRoom { needs: u64, free: u64, keeps: u64 },
    #[error(
        "no room: {needs} bytes are needed, the models here take {held} of the {limit} they may"
    )]
    OverLimit { needs: u64, held: u64, limit: u64 },
    /// The part does not follow on what is there: go on at this byte.
    #[error("the file goes on at byte {0}")]
    GoOnAt(u64),
    #[error("this model was not announced")]
    NotBegun,
    #[error("the rest of the part did not arrive in time; what did is kept")]
    Slow,
    #[error("{0}")]
    Wrong(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// A file that is not whole yet, and how much of it is there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Missing {
    pub path: String,
    pub have: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Put {
    /// Bytes of this file that are there now.
    pub have: u64,
    /// The whole model is there and checked.
    pub whole: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Held {
    pub digest: String,
    pub bytes: u64,
    /// False while it is arriving.
    pub whole: bool,
    /// Unix seconds.
    pub used: u64,
}

/// What `Store::begin` is told, as it crosses the tunnel: the files of the model of that digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Announce {
    pub files: Vec<ModelFile>,
}

/// A machine's store, for who plans what runs there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weights {
    /// Where a model is mounted from: `<root>/sha256-<hex>`.
    pub root: String,
    /// Bytes free on its disk; `None` when it cannot be told.
    pub free: Option<u64>,
    /// How many of them stay free.
    pub keeps: u64,
    pub held: Vec<Held>,
}

pub struct Store {
    root: PathBuf,
    /// Bytes that stay free on the disk whatever is asked.
    reserve: u64,
    /// The most bytes all models here may take.
    max: Option<u64>,
    free: Free,
    /// One change at a time.
    turn: tokio::sync::Mutex<()>,
    /// Held for a moment by who claims a model and by who removes one. `turn` can take minutes, and no deployment waits for it.
    claims: std::sync::Mutex<()>,
    stall: Duration,
    part_time: Duration,
}

/// The digest's 64 digits.
fn hex(digest: &str) -> Result<&str, StoreError> {
    digest
        .strip_prefix("sha256:")
        .filter(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or_else(|| StoreError::Wrong("not a model's digest".into()))
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Bytes of all files below `at`.
fn size_of(at: &Path) -> std::io::Result<u64> {
    let mut n = 0;
    for e in std::fs::read_dir(at)? {
        let e = e?;
        n += match e.file_type()?.is_dir() {
            true => size_of(&e.path())?,
            false => e.metadata()?.len(),
        };
    }
    Ok(n)
}

fn len_of(at: &Path) -> std::io::Result<Option<u64>> {
    match std::fs::symlink_metadata(at) {
        Ok(m) if m.is_file() => Ok(Some(m.len())),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Every folder from `root` down to `at`'s own may be read by the user a service runs as.
fn make_parents(root: &Path, at: &Path) -> std::io::Result<()> {
    let dir = at.parent().expect("a file has a folder");
    std::fs::create_dir_all(dir)?;
    for d in dir.ancestors().take_while(|d| d.starts_with(root)) {
        std::fs::set_permissions(d, Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn sha256_of(at: &Path) -> std::io::Result<String> {
    let mut h = Sha256::new();
    std::io::copy(&mut std::fs::File::open(at)?, &mut h)?;
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn remove(at: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(at) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

impl Store {
    pub fn new(
        root: &Path,
        reserve: u64,
        max: Option<u64>,
        free: Free,
    ) -> Result<Self, StoreError> {
        if !root.is_absolute() {
            return Err(StoreError::Wrong(
                "the models' folder is an absolute path".into(),
            ));
        }
        let root = root.canonicalize()?;
        Ok(Self {
            root,
            reserve,
            max,
            free,
            turn: Default::default(),
            claims: Default::default(),
            stall: STALL,
            part_time: PART_TIME,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state(&self) -> Result<Weights, StoreError> {
        Ok(Weights {
            root: self.root.display().to_string(),
            free: (self.free)(),
            keeps: self.reserve,
            held: self.held()?,
        })
    }

    /// Other times than 30 seconds without a byte and ten minutes for a whole part.
    pub fn with_limits(mut self, stall: Duration, part: Duration) -> Self {
        (self.stall, self.part_time) = (stall, part);
        self
    }

    fn claims(&self) -> std::sync::MutexGuard<'_, ()> {
        self.claims.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the model is all here; from then on it is in use and not removed for its room.
    pub fn claim(&self, digest: &str, now: u64) -> Result<bool, StoreError> {
        let _claims = self.claims();
        hex(digest)?;
        let here = self.whole(digest).is_some();
        if here {
            self.touch(digest, now)?;
        }
        Ok(here)
    }

    /// Removes a model that nobody wants, unless somebody claimed it since it was looked at. Whether it went.
    fn drop_unused(&self, seen: &Held) -> Result<bool, StoreError> {
        let claims = self.claims();
        let mark = std::fs::metadata(self.mark(hex(&seen.digest)?));
        if mark
            .and_then(|m| m.modified())
            .is_ok_and(|t| unix(t) > seen.used)
        {
            return Ok(false);
        }
        self.hide(&seen.digest)?;
        // nobody can claim it any more, and removing a big one takes time
        drop(claims);
        self.drop_model(&seen.digest)?;
        Ok(true)
    }

    fn part(&self, hex: &str) -> PathBuf {
        self.root.join(format!(".part-{hex}"))
    }

    fn mark(&self, hex: &str) -> PathBuf {
        self.root.join(format!(".used-{hex}"))
    }

    /// The model's folder, once all of it is there.
    pub fn whole(&self, digest: &str) -> Option<PathBuf> {
        let at = self.root.join(format!("sha256-{}", hex(digest).ok()?));
        std::fs::symlink_metadata(&at)
            .is_ok_and(|m| m.is_dir())
            .then_some(at)
    }

    /// The digest whose folder this is, by its path alone.
    pub fn digest_at(&self, path: &Path) -> Option<String> {
        let name = path.strip_prefix(&self.root).ok()?.to_str()?;
        let digest = format!("sha256:{}", name.strip_prefix("sha256-")?);
        hex(&digest).is_ok().then_some(digest)
    }

    /// Somebody wants it now.
    pub fn touch(&self, digest: &str, now: u64) -> Result<(), StoreError> {
        let f = std::fs::File::create(self.mark(hex(digest)?))?;
        f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(now))?;
        Ok(())
    }

    /// Every model here, whole or arriving. Anything else in the folder is not ours.
    pub fn held(&self) -> Result<Vec<Held>, StoreError> {
        let mut all = Vec::new();
        for e in std::fs::read_dir(&self.root)? {
            let e = e?;
            let name = e.file_name();
            let name = name.to_str().unwrap_or_default();
            let (h, whole) = match (name.strip_prefix("sha256-"), name.strip_prefix(".part-")) {
                (Some(h), _) => (h, true),
                (_, Some(h)) => (h, false),
                _ => continue,
            };
            let digest = format!("sha256:{h}");
            if hex(&digest).is_err() || !e.file_type()?.is_dir() {
                continue;
            }
            // without a mark, as when it was lost: when the folder was last changed
            let used = std::fs::metadata(self.mark(h)).or_else(|_| e.metadata())?;
            let of = |dir: &str| match size_of(&e.path().join(dir)) {
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
                r => r,
            };
            all.push(Held {
                bytes: match whole || !self.arriving(h)? {
                    // or what is left of a removed one
                    true => of("")?,
                    false => of("open")? + of("done")?,
                },
                used: unix(used.modified()?),
                digest,
                whole,
            });
        }
        all.sort_by(|a, b| a.digest.cmp(&b.digest));
        Ok(all)
    }

    /// Takes a model out of its real name, so that a half removed one never passes for whole.
    fn hide(&self, digest: &str) -> Result<(), StoreError> {
        if let Some(at) = self.whole(digest) {
            let gone = self.part(hex(digest)?);
            remove(&gone)?;
            std::fs::rename(at, gone)?;
        }
        Ok(())
    }

    fn drop_model(&self, digest: &str) -> Result<(), StoreError> {
        let h = hex(digest)?;
        self.hide(digest)?;
        remove(&self.part(h))?;
        match std::fs::remove_file(self.mark(h)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Announces a model: what of it is still missing, `[]` when it is all here. Refused before the first byte when there is no
    /// room; room is made only from models that nobody `wanted` and that were not in use for a day, the oldest first, and
    /// only when that is enough.
    pub async fn begin(
        &self,
        digest: &str,
        files: &[ModelFile],
        wanted: &BTreeSet<String>,
        now: u64,
    ) -> Result<Vec<Missing>, StoreError> {
        let h = hex(digest)?;
        let is = digest_of(files).map_err(|e| StoreError::Wrong(e.0))?;
        if is != digest {
            return Err(StoreError::Wrong(
                "these files are not the model of that digest".into(),
            ));
        }
        let _turn = self.turn.lock().await;
        if let Some(at) = self.whole(digest) {
            // whole by its name; a file cut short since then shows in its size
            for f in files {
                if len_of(&at.join(&f.path))? != Some(f.size) {
                    return Err(StoreError::Wrong(format!(
                        "the model here is damaged at {}: remove {}",
                        f.path,
                        at.display()
                    )));
                }
            }
            self.touch(digest, now)?;
            return Ok(vec![]);
        }
        let part = self.part(h);
        // what is left of a removed one is no beginning
        if !self.arriving(h)? {
            remove(&part)?;
        }
        let mut missing = Vec::new();
        let mut needs = 0u64;
        for f in files {
            if len_of(&part.join("done").join(&f.path))? == Some(f.size) {
                continue;
            }
            let have = len_of(&part.join("open").join(&f.path))?
                .unwrap_or(0)
                .min(f.size);
            needs = needs.saturating_add(f.size - have);
            missing.push(Missing {
                path: f.path.clone(),
                have,
            });
        }
        self.make_room(digest, needs, wanted, now)?;
        std::fs::create_dir_all(part.join("done"))?;
        // beside and renamed: half a list would stand for what arrived
        let new = part.join("manifest.new");
        let mut to = std::fs::File::create(&new)?;
        to.write_all(&serde_json::to_vec(files).map_err(std::io::Error::from)?)?;
        to.sync_all()?;
        std::fs::rename(new, part.join("manifest.json"))?;
        self.touch(digest, now)?;
        Ok(missing)
    }

    /// Whether a model is arriving there, also when its list cannot be read. If not, it is what is left of a removed one, which
    /// may have a file called like the list.
    fn arriving(&self, hex: &str) -> std::io::Result<bool> {
        let part = self.part(hex);
        Ok(part.join("manifest.json").try_exists()? && part.join("done").is_dir())
    }

    fn announced(&self, hex: &str) -> std::io::Result<Vec<ModelFile>> {
        let b = std::fs::read(self.part(hex).join("manifest.json"))?;
        serde_json::from_slice(&b).map_err(Into::into)
    }

    fn make_room(
        &self,
        digest: &str,
        needs: u64,
        wanted: &BTreeSet<String>,
        now: u64,
    ) -> Result<(), StoreError> {
        let held = self.held()?;
        let free = (self.free)().ok_or_else(|| std::io::Error::other(UNREAD))?;
        // what is still to come of the other models counts as taken
        let mut promised = 0;
        let mut takes = Vec::new();
        for h in &held {
            let mut all = h.bytes;
            if !h.whole && h.digest != digest {
                let files = self.announced(hex(&h.digest)?).unwrap_or_default();
                let whole = files.iter().map(|f| f.size).fold(0, u64::saturating_add);
                promised += whole.saturating_sub(h.bytes);
                all = all.max(whole);
            }
            takes.push((h, all));
        }
        let free = free.saturating_sub(promised);
        let total: u64 = takes.iter().map(|(_, all)| all).sum();
        let short = |gained: u64| {
            if needs.saturating_add(self.reserve) > free.saturating_add(gained) {
                let keeps = self.reserve;
                return Some(StoreError::NoRoom { needs, free, keeps });
            }
            let limit = self.max?;
            let held = total - gained;
            let over = held.saturating_add(needs) > limit;
            over.then_some(StoreError::OverLimit { needs, held, limit })
        };
        takes.retain(|(h, _)| {
            h.digest != digest
                && !wanted.contains(&h.digest)
                && h.used.saturating_add(SAFE_SECS) < now
        });
        takes.sort_by_key(|(h, _)| h.used);
        let (mut gained, mut go) = (0, Vec::new());
        let mut old = takes.into_iter();
        while let Some(e) = short(gained) {
            let Some((h, all)) = old.next() else {
                // as it is, not as it would be
                return Err(short(0).unwrap_or(e));
            };
            gained += all;
            go.push((h, all));
        }
        let mut gained = 0;
        for (h, all) in go {
            if self.drop_unused(h)? {
                gained += all;
            }
        }
        // one of them may have been claimed just now
        short(gained).map_or(Ok(()), Err)
    }

    /// One part of one file. The last part of a file is checked against its sum, and the last file makes the model whole.
    /// What arrived before a break stays; what is wrong goes.
    pub async fn put<E: std::fmt::Display>(
        &self,
        digest: &str,
        path: &str,
        offset: u64,
        mut body: impl Stream<Item = Result<Bytes, E>> + Send + Unpin,
        now: u64,
    ) -> Result<Put, StoreError> {
        let h = hex(digest)?;
        let _turn = self.turn.lock().await;
        let part = self.part(h);
        let files = self.announced(h).map_err(|e| match e.kind() {
            ErrorKind::NotFound => StoreError::NotBegun,
            _ => e.into(),
        })?;
        let f = files
            .iter()
            .find(|f| f.path == path && check_model_path(path).is_ok());
        let f = f.ok_or_else(|| StoreError::Wrong("no file of this model".into()))?;
        let (open, done) = (part.join("open").join(path), part.join("done").join(path));
        if len_of(&done)?.is_some() {
            return Err(StoreError::GoOnAt(f.size));
        }
        let have = len_of(&open)?.unwrap_or(0);
        if offset != have {
            return Err(StoreError::GoOnAt(have));
        }
        let takes = (f.size - have).min(MAX_PART);
        // others use the disk too: asked again for each part
        let free = (self.free)().ok_or_else(|| std::io::Error::other(UNREAD))?;
        if takes.saturating_add(self.reserve) > free {
            self.drop_model(digest)?;
            return Err(StoreError::NoRoom {
                needs: f.size - have,
                free,
                keeps: self.reserve,
            });
        }
        make_parents(&part, &open)?;
        let got = match self.receive(&open, have, takes, f.size, &mut body).await {
            Err(StoreError::Io(e)) if e.kind() == ErrorKind::StorageFull => {
                self.drop_model(digest)?;
                return Err(StoreError::NoRoom {
                    needs: f.size - have,
                    free: 0,
                    keeps: self.reserve,
                });
            }
            r => r?,
        };
        self.touch(digest, now)?;
        let have = have + got;
        if have < f.size {
            return Ok(Put { have, whole: false });
        }
        let read = open.clone();
        let sum = tokio::task::spawn_blocking(move || sha256_of(&read)).await;
        if f.sha256 != Some(sum.map_err(std::io::Error::other)??) {
            std::fs::remove_file(&open)?;
            return Err(StoreError::Wrong(format!(
                "{path}: not what its sha256 says"
            )));
        }
        std::fs::set_permissions(&open, Permissions::from_mode(0o644))?;
        make_parents(&part, &done)?;
        std::fs::rename(&open, &done)?;
        for f in &files {
            if len_of(&part.join("done").join(&f.path))? != Some(f.size) {
                return Ok(Put { have, whole: false });
            }
        }
        std::fs::rename(part.join("done"), self.root.join(format!("sha256-{h}")))?;
        remove(&part)?;
        Ok(Put { have, whole: true })
    }

    /// Appends a part of at most `takes` bytes to the `have` that are at `open`. A full disk may show only when the last of it is
    /// written out, so that is inside here too. What arrived before a break stays.
    async fn receive<E: std::fmt::Display>(
        &self,
        open: &Path,
        have: u64,
        takes: u64,
        size: u64,
        body: &mut (impl Stream<Item = Result<Bytes, E>> + Send + Unpin),
    ) -> Result<u64, StoreError> {
        let mut to = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(open)
            .await?;
        let end = tokio::time::Instant::now() + self.part_time;
        let mut got = 0;
        loop {
            let by = end.min(tokio::time::Instant::now() + self.stall);
            let c = match tokio::time::timeout_at(by, body.next()).await {
                Ok(None) => break,
                Ok(Some(Ok(c))) => c,
                Ok(Some(Err(e))) => {
                    to.flush().await?;
                    return Err(std::io::Error::other(e.to_string()).into());
                }
                Err(_) => {
                    to.flush().await?;
                    return Err(StoreError::Slow);
                }
            };
            got += c.len() as u64;
            if got > takes {
                to.flush().await?;
                to.set_len(have).await?;
                return Err(StoreError::Wrong("more than the part may hold".into()));
            }
            to.write_all(&c).await?;
        }
        to.flush().await?;
        if have + got == size {
            to.sync_all().await?;
        }
        Ok(got)
    }

    /// Marks what is wanted as used now, and removes what nobody wanted for fourteen days. How many went.
    pub async fn clean(&self, wanted: &BTreeSet<String>, now: u64) -> Result<usize, StoreError> {
        let _turn = self.turn.lock().await;
        let mut gone = 0;
        for h in self.held()? {
            if wanted.contains(&h.digest) {
                self.touch(&h.digest, now)?;
            } else if h.used.saturating_add(KEEP_SECS) < now {
                gone += usize::from(self.drop_unused(&h)?);
            }
        }
        Ok(gone)
    }
}
