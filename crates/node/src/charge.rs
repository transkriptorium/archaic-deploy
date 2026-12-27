//! Who is in charge: the one holder of `charge.lock` in the state folder. Only that node starts or stops containers of the machine and
//! writes the folder. The kernel drops a lock with the process that held it, so a crash or a reboot leaves nobody in charge and never
//! two.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

pub const FILE: &str = "charge.lock";

pub struct Charge {
    path: PathBuf,
    held: Mutex<Option<File>>,
}

impl Charge {
    pub fn new(dir: &Path) -> Charge {
        Charge {
            path: dir.join(FILE),
            held: Mutex::default(),
        }
    }

    fn open(&self) -> io::Result<File> {
        let mut o = OpenOptions::new();
        o.write(true).create(true).truncate(false).mode(0o600);
        o.open(&self.path)
    }

    /// Takes the charge when nobody has it; `false` when somebody else has.
    pub fn try_take(&self) -> io::Result<bool> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if held.is_some() {
            return Ok(true);
        }
        let f = self.open()?;
        match f.try_lock() {
            Ok(()) => {
                *held = Some(f);
                Ok(true)
            }
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// Waits for the charge, looking again every half second.
    pub async fn take(&self) -> io::Result<()> {
        while !self.try_take()? {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Ok(())
    }

    /// Gives the charge up; whoever waits for it gets it.
    pub fn release(&self) {
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Whether another process holds it. Only to ask after `release`: what this one holds would answer yes.
    pub fn taken_by_other(&self) -> bool {
        let asked = self.open().map(|f| f.try_lock_shared());
        matches!(asked, Ok(Err(TryLockError::WouldBlock)))
    }
}

#[cfg(test)]
mod tests {
    use super::Charge;

    #[test]
    fn one_holder_at_a_time_and_a_dropped_one_frees_it() {
        let dir = std::env::temp_dir().join(format!("charge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (Charge::new(&dir), Charge::new(&dir));
        assert!(a.try_take().unwrap());
        assert!(!b.try_take().unwrap());
        a.release();
        assert!(!a.taken_by_other());
        assert!(b.try_take().unwrap());
        assert!(a.taken_by_other());
        assert!(!a.try_take().unwrap());
        drop(b);
        assert!(a.try_take().unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
