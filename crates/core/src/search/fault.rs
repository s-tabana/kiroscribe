//! 索引の処理を呼ぶスレッドだけで、指定した回から連続して失敗させる。

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rusqlite::ffi;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fault {
    Locked,
    Full,
    ReadOnly,
    Read,
    Count,
    OpenFolder,
}

#[derive(Debug)]
pub(super) struct Plan {
    pub fault: Fault,
    pub first: usize,
    pub length: usize,
    pub calls: usize,
    pub failed: Vec<&'static str>,
    pub failed_counts: BTreeSet<PathBuf>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Plan>> = const { RefCell::new(None) };
}

pub(super) fn active() -> bool {
    ACTIVE.with_borrow(Option::is_some)
}

impl Plan {
    pub fn normal() -> Self {
        Self::new(Fault::Read, 1, 0)
    }

    pub fn new(fault: Fault, first: usize, length: usize) -> Self {
        Self {
            fault,
            first,
            length,
            calls: 0,
            failed: Vec::new(),
            failed_counts: BTreeSet::new(),
        }
    }

    pub fn failed_at(site: &str) -> bool {
        ACTIVE.with_borrow(|active| active.as_ref().unwrap().failed.contains(&site))
    }

    pub fn run(self, action: impl FnOnce()) -> Self {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ACTIVE.take();
            }
        }
        assert!(ACTIVE.replace(Some(self)).is_none());
        let _reset = Reset;
        action();
        ACTIVE.take().unwrap()
    }

    fn fail(&mut self, site: &'static str) -> bool {
        self.calls += 1;
        if (self.first..self.first + self.length).contains(&self.calls) {
            self.failed.push(site);
            return true;
        }
        false
    }
}

fn error(code: i32) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)
}

pub(super) fn write(site: &'static str) -> rusqlite::Result<()> {
    ACTIVE.with_borrow_mut(|active| {
        let Some(plan) = active else { return Ok(()) };
        let code = match plan.fault {
            Fault::Locked => ffi::SQLITE_BUSY,
            Fault::Full => ffi::SQLITE_FULL,
            Fault::ReadOnly => ffi::SQLITE_READONLY,
            _ => return Ok(()),
        };
        if plan.fail(site) {
            Err(error(code))
        } else {
            Ok(())
        }
    })
}

pub(super) fn read(site: &'static str) -> rusqlite::Result<()> {
    ACTIVE.with_borrow_mut(|active| {
        if active
            .as_mut()
            .is_some_and(|p| p.fault == Fault::Read && p.fail(site))
        {
            return Err(error(ffi::SQLITE_IOERR_READ));
        }
        Ok(())
    })
}

pub(super) fn count(folder: &Path) -> rusqlite::Result<()> {
    ACTIVE.with_borrow_mut(|active| {
        let Some(plan) = active.as_mut().filter(|p| p.fault == Fault::Count) else {
            return Ok(());
        };
        if plan.fail("count_folder_excluding") {
            plan.failed_counts.insert(folder.to_owned());
            return Err(error(ffi::SQLITE_IOERR_READ));
        }
        plan.failed_counts.remove(folder);
        Ok(())
    })
}

pub(super) fn open_folder() -> std::io::Result<()> {
    ACTIVE.with_borrow_mut(|active| {
        if active
            .as_mut()
            .is_some_and(|p| p.fault == Fault::OpenFolder && p.fail("Root::open"))
        {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    })
}
