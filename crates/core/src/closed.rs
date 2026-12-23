//! Containers that run code people write, or handle it. A plan says which of these it is, and nothing else: the walls belong to this table, on the machine that
//! starts the container, so whoever sends a plan can neither leave one out nor move it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Mount;

/// Root file system read-only, no capabilities, no new privileges, no card, no writable mount, a user of its own, and `walls`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Closed {
    /// A glue function.
    Function,
    /// One that takes images, and fetches them from the gateway.
    ImageFunction,
    /// `glue builder`: compiles functions.
    Builder,
    /// `glue publisher`: pushes them to the registry.
    Publisher,
}

/// Raising a number replaces no running container: it holds from its next start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Walls {
    /// With what it writes to `/work`, and no swap.
    pub memory_mib: u32,
    /// Threads count as well.
    pub pids: u32,
    pub cpus: u32,
    /// `/work`, in memory and gone with the container.
    pub work_mib: Option<u32>,
    /// Without one it is on a network that leads nowhere, and only its machine reaches it.
    pub way_out: bool,
}

/// Users of closed containers are this and the port on the machine, which no two have. No person, package or range for user namespaces is up there.
const USERS_FROM: u32 = 2_000_000_000;
const SECRETS: &str = "/run/secrets/";
const RECEIPT: &str = "/run/secrets/receipt";
/// Where a function may fetch images from, and how large one may be.
const IMAGES_FROM: &str = "GLUE_IMAGES_FROM";
const IMAGE_MAX: &str = "GLUE_IMAGE_MAX_MIB";

impl Closed {
    /// A function's memory is what its image says of itself: four calls at once of 512 MiB, or two of 2 GiB with images, and what is in front of them.
    pub fn walls(self) -> Walls {
        let of = |memory_mib, pids, cpus, work_mib, way_out| Walls {
            memory_mib,
            pids,
            cpus,
            work_mib,
            way_out,
        };
        match self {
            Self::Function => of(2304, 256, 1, None, false),
            Self::ImageFunction => of(4736, 256, 2, None, true),
            // four compilers of 4 GiB, and its folder
            Self::Builder => of(18432, 2048, 4, Some(2048), false),
            Self::Publisher => of(512, 128, 1, None, true),
        }
    }

    pub fn is_function(self) -> bool {
        matches!(self, Self::Function | Self::ImageFunction)
    }

    /// As it is written in a catalogue.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::ImageFunction => "image_function",
            Self::Builder => "builder",
            Self::Publisher => "publisher",
        }
    }

    pub fn user(port: u16) -> u32 {
        USERS_FROM + u32::from(port)
    }
}

/// `registry/archaic/glue-reading-vote@sha256:...` is `glue-reading-vote`.
fn repository(image: &str) -> &str {
    let name = image.split('@').next().unwrap_or_default();
    let last = name.rsplit('/').next().unwrap_or_default();
    last.split(':').next().unwrap_or_default()
}

/// Whether an image and its walls belong together, and whether anything comes with it that would be a hole in them. `args` are those beside the port.
pub fn check_closed(
    image: &str,
    closed: Option<Closed>,
    args: &[String],
    env: &BTreeMap<String, String>,
    mounts: &[Mount],
) -> Result<(), String> {
    let repo = repository(image);
    let Some(closed) = closed else {
        return if repo.starts_with("glue-") {
            Err(format!("{repo} runs only `closed`"))
        } else {
            Ok(())
        };
    };
    let fits = match closed {
        Closed::Builder => repo == "glue-builder",
        Closed::Publisher => repo == "glue-publisher",
        Closed::Function | Closed::ImageFunction => {
            repo.starts_with("glue-") && !["glue-builder", "glue-publisher"].contains(&repo)
        }
    };
    if !fits {
        return Err(format!(
            "{repo} is no image for `closed: {}`",
            closed.as_str()
        ));
    }
    if closed != Closed::Publisher && !args.is_empty() {
        return Err(format!("{repo} takes no arguments"));
    }
    let known = |k: &String| {
        closed == Closed::ImageFunction && [IMAGES_FROM, IMAGE_MAX].contains(&k.as_str())
    };
    if let Some(k) = env.keys().find(|k| !known(k)) {
        return Err(format!("{repo} takes no variable {k}"));
    }
    let secret = |m: &Mount| {
        let name = m.container_path.strip_prefix(SECRETS);
        m.read_only && name.is_some_and(|n| !n.is_empty() && !n.contains(['/', '.']))
    };
    let mounts_ok = match closed {
        Closed::Function | Closed::ImageFunction => mounts.is_empty(),
        Closed::Builder => matches!(mounts, [m] if secret(m) && m.container_path == RECEIPT),
        Closed::Publisher => mounts.iter().all(secret),
    };
    if !mounts_ok {
        return Err(match closed {
            Closed::Function | Closed::ImageFunction => format!("{repo} takes no mounts"),
            Closed::Builder => format!("{repo} takes one mount, read-only at {RECEIPT}"),
            Closed::Publisher => format!("{repo} takes only read-only files in {SECRETS}"),
        });
    }
    Ok(())
}
