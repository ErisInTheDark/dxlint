//! dxlint: an extremely fast linter whose rules are written in the
//! `.dx` language.
//!
//! - [`config`] reads `.dx` files (macros, imports, parsing)
//! - [`pattern`] is the regex subset matchers are written in
//! - [`grammar`] turns matchers into layers and parses files into trees
//! - [`expr`] evaluates formatter expressions
//! - [`engine`] runs formatters over trees and applies fixes
//! - `vm` evaluates attributes and rule conditions lowered to typed code

pub mod cli;
pub use dx_config as config;
pub mod engine;
pub use dx_runtime::expr;
pub use dx_grammar as grammar;
pub use dx_names as names;
pub use dx_semantic as semantic;
#[cfg(test)]
mod grammar_tests;
#[cfg(test)]
mod runtime_tests;
pub mod lsp;
pub use dx_core::{alloc, fx_hash, levers, parts, path_globs, reads, sampler};
pub use dx_tree::{footprint, line_index};
pub use dx_pattern as pattern;
#[cfg(feature = "work")]
pub use dx_core::work;
pub(crate) use dx_runtime::vm;

/// The test binary allocates like the shipped one (`main.rs`): `npm run
/// check` runs fixtures and self-lint from it.
#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: alloc::Pooled = alloc::Pooled;

/// A crash ends the process with its exit code instead of a modal error
/// dialog: dxlint runs unattended (CI, editors, batch runs, test runs), where
/// a dialog blocks until someone clicks it. Child processes inherit the mode.
#[cfg(windows)]
pub fn no_error_dialogs() {
    const SEM_FAILCRITICALERRORS: u32 = 0x0001;
    const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;
    const SEM_NOOPENFILEERRORBOX: u32 = 0x8000;
    extern "system" {
        fn SetErrorMode(mode: u32) -> u32;
    }
    // SAFETY: SetErrorMode only sets this process's error mode.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX); }
}

#[cfg(not(windows))]
pub fn no_error_dialogs() {}

/// The variable a launcher (the npm `dxlint` command) names itself in.
const LAUNCHER_PID: &str = "DXLINT_PARENT_PID";

/// Ends the process when its launcher ends: killing a process leaves its
/// children running (always on Windows), and a killed launcher can't stop
/// this one itself. The variable is taken out of the environment so
/// processes this one starts don't watch the launcher too. Call while the
/// process is still single-threaded.
pub fn exit_with_launcher() {
    let Some(pid) = std::env::var(LAUNCHER_PID).ok().and_then(|pid| pid.parse::<u32>().ok()) else { return };
    std::env::remove_var(LAUNCHER_PID);
    let _ = std::thread::Builder::new().name("launcher".into()).spawn(move || {
        if launcher_ended(pid) { std::process::exit(2) }
    });
}

/// Waits until process `pid` ends; false when it can't be watched.
#[cfg(windows)]
fn launcher_ended(pid: u32) -> bool {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const INFINITE: u32 = u32::MAX;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: waits on and closes only the handle opened here.
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            // No such process: it ended before we looked.
            return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER);
        }
        WaitForSingleObject(handle, INFINITE);
        CloseHandle(handle);
    }
    true
}

#[cfg(not(windows))]
fn launcher_ended(pid: u32) -> bool {
    while std::os::unix::process::parent_id() == pid {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    true
}

/// Test binaries have no `main` of ours: the C runtime calls this before the
/// test harness starts.
#[cfg(all(test, windows))]
#[used]
#[unsafe(link_section = ".CRT$XCU")]
static TEST_NO_ERROR_DIALOGS: extern "C" fn() = {
    extern "C" fn set() { no_error_dialogs() }
    set
};

#[cfg(all(test, windows))]
#[test]
fn test_processes_never_show_crash_dialogs() {
    extern "system" {
        fn GetErrorMode() -> u32;
    }
    // SAFETY: reads this process's error mode.
    assert_ne!(unsafe { GetErrorMode() } & 0x0002, 0, "a crashing test would block on a dialog");
}
