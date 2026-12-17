//! Runs commands from the config (config_override_command / config_override_write_command /
//! password_command) so that macOS privacy checks (TCC) judge the command itself, not Queryfolio.
//!
//! macOS attributes a child process to its "responsible" app. `op` reads 1Password's group
//! container to find the desktop app integration; with Queryfolio as the responsible app the
//! read is refused (`kTCCServiceSystemPolicyAppDataDetailed`, no prompt), and `op` then fails
//! with "No accounts configured for use with 1Password CLI". It works from a terminal because
//! the terminal is responsible there. Disclaiming responsibility makes `op` its own
//! responsible process, and 1Password's own container is then readable by it.
//!
//! Responsibility can only be disclaimed through `posix_spawn` attributes, which
//! `tokio::process::Command` does not expose. So Queryfolio starts its own executable with
//! `EXEC_DISCLAIMED_FLAG`, and that process replaces itself with the command through
//! `posix_spawn` + `POSIX_SPAWN_SETEXEC`: the pid stays the same, so the caller's timeout and
//! kill-on-drop reach the real command.

/// First argument that turns the process into the launcher. Handled before anything else in
/// `main`, so no window, runtime or single-instance handling is started.
pub const EXEC_DISCLAIMED_FLAG: &str = "--exec-disclaimed";

/// Replaces this process with the requested command when started with `EXEC_DISCLAIMED_FLAG`.
/// Returns normally otherwise.
pub fn exec_if_requested() {
    #[cfg(target_os = "macos")]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().as_deref() == Some(std::ffi::OsStr::new(EXEC_DISCLAIMED_FLAG)) {
            let argv: Vec<std::ffi::OsString> = args.collect();
            std::process::exit(macos::exec(&argv));
        }
    }
}

/// The command to run `program args...` as a config command.
pub fn setting_command(program: &str, args: &[String]) -> tokio::process::Command {
    // Unit tests run inside the test harness binary, which does not handle the flag.
    #[cfg(all(target_os = "macos", not(test)))]
    if let Ok(exe) = std::env::current_exe() {
        let mut command = tokio::process::Command::new(exe);
        command.arg(EXEC_DISCLAIMED_FLAG).arg(program).args(args);
        return command;
    }
    let mut command = tokio::process::Command::new(program);
    command.args(args);
    command
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, c_int, CString, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::ptr;

    type SetDisclaim = unsafe extern "C" fn(*mut libc::posix_spawnattr_t, c_int) -> c_int;

    /// Only returns (with an exit code) when the command could not be started.
    pub fn exec(argv: &[OsString]) -> i32 {
        let Some(program) = argv.first() else {
            eprintln!("queryfolio: {} needs a command", super::EXEC_DISCLAIMED_FLAG);
            return 127;
        };
        let Ok(c_args) = argv
            .iter()
            .map(|a| CString::new(a.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
        else {
            eprintln!("queryfolio: an argument contains a NUL byte");
            return 127;
        };
        let mut c_argv: Vec<*mut c_char> =
            c_args.iter().map(|a| a.as_ptr() as *mut c_char).collect();
        c_argv.push(ptr::null_mut());

        let rc = unsafe {
            let mut attr: libc::posix_spawnattr_t = ptr::null_mut();
            let rc = libc::posix_spawnattr_init(&mut attr);
            if rc != 0 {
                rc
            } else {
                // The Rust runtime ignores SIGPIPE, and an ignored signal stays ignored across
                // exec: restore the default as std's Command does for its children.
                let mut sigdefault: libc::sigset_t = 0;
                libc::sigemptyset(&mut sigdefault);
                libc::sigaddset(&mut sigdefault, libc::SIGPIPE);
                libc::posix_spawnattr_setsigdefault(&mut attr, &sigdefault);
                let mut empty_mask: libc::sigset_t = 0;
                libc::sigemptyset(&mut empty_mask);
                libc::posix_spawnattr_setsigmask(&mut attr, &empty_mask);
                // Without SETEXEC posix_spawn would start a second process that the caller can
                // neither wait for nor kill, so a failure here stops instead.
                let rc = libc::posix_spawnattr_setflags(
                    &mut attr,
                    (libc::POSIX_SPAWN_SETEXEC
                        | libc::POSIX_SPAWN_SETSIGDEF
                        | libc::POSIX_SPAWN_SETSIGMASK) as libc::c_short,
                );
                if rc != 0 {
                    libc::posix_spawnattr_destroy(&mut attr);
                    eprintln!(
                        "queryfolio: cannot prepare to run {}: {}",
                        program.to_string_lossy(),
                        std::io::Error::from_raw_os_error(rc)
                    );
                    return 127;
                }
                // Private libSystem function (used by terminals and debuggers for the same
                // purpose); looked up at run time so a system without it still runs the command.
                // Declared with an int flag as in Chromium's base/process/launch_mac.cc (LLDB
                // uses bool, which is passed the same way in a register on arm64 and x86_64).
                let symbol = libc::dlsym(
                    libc::RTLD_DEFAULT,
                    c"responsibility_spawnattrs_setdisclaim".as_ptr(),
                );
                let disclaimed = !symbol.is_null() && {
                    let set_disclaim: SetDisclaim = std::mem::transmute(symbol);
                    set_disclaim(&mut attr, 1) == 0
                };
                if !disclaimed {
                    // Only shown when the command fails, which is when it may explain why.
                    eprintln!(
                        "queryfolio: could not disclaim responsibility; macOS privacy checks apply to Queryfolio"
                    );
                }
                let mut pid: libc::pid_t = 0;
                let rc = libc::posix_spawnp(
                    &mut pid,
                    c_argv[0],
                    ptr::null(),
                    &attr,
                    c_argv.as_ptr(),
                    *libc::_NSGetEnviron(),
                );
                libc::posix_spawnattr_destroy(&mut attr);
                rc
            }
        };
        eprintln!(
            "queryfolio: cannot run {}: {}",
            program.to_string_lossy(),
            std::io::Error::from_raw_os_error(rc)
        );
        127
    }
}
