//! Folder change notifications: lets a long-lived process skip checking
//! files it read while nothing in their folders moved. Windows only; where
//! watching is unsupported or fails, a [`Watch`] is never quiet, so its
//! owner checks every time, as without one.

use std::path::Path;

/// Notifications for some folders, armed when made.
pub struct Watch {
    #[cfg(windows)]
    handles: Vec<win::Handle>,
    armed: bool,
}

/// What a [`Watch`] reports.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Changes {
    /// Files or folders made, removed or renamed.
    Names,
    /// Those, and files written.
    Writes,
}

impl Watch {
    /// A watch that never reports quiet.
    pub fn none() -> Watch {
        Watch {
            #[cfg(windows)]
            handles: Vec::new(),
            armed: false,
        }
    }

    /// Watches `dirs` for `changes`, each folder alone or, with `subtree`,
    /// everything below it too. Arm it before reading what it guards: a
    /// change between the read and arming would go unseen.
    pub fn new<'p>(dirs: impl IntoIterator<Item = &'p Path>, subtree: bool, changes: Changes) -> Watch {
        #[cfg(windows)]
        {
            let mut dirs: Vec<&Path> = dirs.into_iter().collect();
            dirs.sort_unstable();
            dirs.dedup();
            let mut handles = Vec::with_capacity(dirs.len());
            for dir in &dirs {
                match win::watch(dir, subtree, changes) {
                    Some(handle) => handles.push(handle),
                    None => return Watch { handles, armed: false },
                }
            }
            Watch { armed: !handles.is_empty(), handles }
        }
        #[cfg(not(windows))]
        {
            let _ = (dirs.into_iter().count(), subtree, changes);
            Watch::none()
        }
    }

    /// Whether nothing it watches changed since it was made or last asked.
    pub fn quiet(&self) -> bool {
        if !self.armed { return false }
        #[cfg(windows)]
        {
            let mut quiet = true;
            for &handle in &self.handles {
                quiet &= win::drained(handle);
            }
            quiet
        }
        #[cfg(not(windows))]
        { false }
    }
}

#[cfg(windows)]
impl Drop for Watch {
    fn drop(&mut self) {
        for &handle in &self.handles {
            win::close(handle);
        }
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use super::Changes;

    pub type Handle = *mut c_void;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const WAIT_OBJECT_0: u32 = 0;
    const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x1;
    const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x2;
    const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x8;
    const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x10;

    #[link(name = "kernel32")]
    extern "system" {
        fn FindFirstChangeNotificationW(path: *const u16, subtree: i32, filter: u32) -> Handle;
        fn FindNextChangeNotification(handle: Handle) -> i32;
        fn FindCloseChangeNotification(handle: Handle) -> i32;
        fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
    }

    pub fn watch(dir: &Path, subtree: bool, changes: Changes) -> Option<Handle> {
        let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
        wide.push(0);
        let names = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;
        let filter = match changes {
            Changes::Names => names,
            Changes::Writes => names | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE,
        };
        // SAFETY: `wide` is a NUL-terminated path that outlives the call.
        let handle = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), i32::from(subtree), filter) };
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(handle)
    }

    /// Whether `handle` had no notification; any pending ones are consumed.
    pub fn drained(handle: Handle) -> bool {
        // SAFETY: `handle` came from `watch` and is open until `close`.
        let mut signalled = unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
        let quiet = !signalled;
        while signalled {
            // SAFETY: as above.
            if unsafe { FindNextChangeNotification(handle) } == 0 { return false }
            // SAFETY: as above.
            signalled = unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
        }
        quiet
    }

    pub fn close(handle: Handle) {
        // SAFETY: `handle` came from `watch`; each is closed once, on drop.
        unsafe { FindCloseChangeNotification(handle) };
    }
}
