//! What the process that runs YouTube's player script may ask of the kernel: memory, its two
//! pipes and its time limit, and nothing else.
//!
//! QuickJS gives a script no file, network or system access, so this is for the day a bug in
//! QuickJS lets one run machine code of its own (RUSTSEC-2026-0709 was that kind). Without a
//! filter that code could do whatever the user can: read their files and send them anywhere. With
//! it, it can use up the processor (it can switch off its own time limit) and send the engine a
//! wrong answer.
//!
//! A call that is not on the list is refused (EPERM), which is not fatal: should a newer glibc try
//! one more, it can go on without it, and so can the songs.

use std::collections::BTreeMap;

use seccompiler::{
    BackendError, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
    SeccompFilter, SeccompRule, TargetArch,
};

/// Puts the process, every thread of it, behind the filter. For good: it can't be taken off.
pub(super) fn lock_down() -> Result<(), String> {
    // SAFETY: reads the time zone's file, for the scripts' dates. glibc would do it at the first
    // one, which is too late.
    unsafe { libc::tzset() };
    let filter = filter().map_err(|e| e.to_string())?;
    seccompiler::apply_filter_all_threads(&filter).map_err(|e| e.to_string())
}

fn filter() -> Result<BpfProgram, BackendError> {
    use SeccompCmpOp::{Eq, MaskedEq};
    // One rule: argument `arg`, an int, passes `test` against `value`.
    let only = |arg: u8, test: SeccompCmpOp, value: u32| {
        SeccompCondition::new(arg, SeccompCmpArgLen::Dword, test, value.into())
            .and_then(|c| SeccompRule::new(vec![c]))
    };
    let not_code = || only(2, MaskedEq(libc::PROT_EXEC as u64), 0);
    let mut allowed = BTreeMap::from([
        (libc::SYS_mmap, vec![not_code()?]),
        (libc::SYS_mprotect, vec![not_code()?]),
        (libc::SYS_read, vec![only(0, Eq, 0)?]),
        // Replies, and what goes wrong.
        (libc::SYS_write, vec![only(0, Eq, 1)?, only(0, Eq, 2)?]),
        // How `abort` ends its own process.
        (libc::SYS_tgkill, vec![only(0, Eq, std::process::id())?]),
    ]);
    for call in [
        libc::SYS_brk,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        // The time limit.
        libc::SYS_alarm,
        // The end of a thread, of the process, and of one that crashed.
        libc::SYS_futex,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_sigaltstack,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_getpid,
        libc::SYS_gettid,
        // A map's random seed.
        libc::SYS_getrandom,
        // The time, on a machine whose clock can't be read without a call.
        libc::SYS_clock_gettime,
        libc::SYS_gettimeofday,
    ] {
        // No rules: whatever its arguments.
        allowed.insert(call, Vec::new());
    }
    SeccompFilter::new(
        allowed,
        SeccompAction::Errno(libc::EPERM as u32),
        SeccompAction::Allow,
        TargetArch::try_from(std::env::consts::ARCH)?,
    )?
    .try_into()
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, ExitStatus, Stdio};
    use std::sync::mpsc;

    use super::lock_down;

    /// The filter holds for a whole process and for good, so what needs it on runs in a copy of
    /// this test program, where this says which part of the test to run.
    const PART: &str = "YTMFAST_TEST_LOCKED_DOWN";

    /// Runs `part` of `test` in a process of its own, and says how that ended.
    fn in_a_copy(test: &str, part: &str) -> (ExitStatus, String) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg(format!("solver::lockdown::tests::{test}"))
            .env(PART, part)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        (out.status, said.into_owned())
    }

    /// Fails the test unless the filter refused `done`.
    fn refused<T>(what: &str, done: io::Result<T>) {
        let refused = matches!(&done, Err(e) if e.raw_os_error() == Some(libc::EPERM));
        assert!(refused, "{what}: {:?}", done.map(|_| "it worked"));
    }

    /// A system call by its number, past anything the standard library does before it.
    fn call(number: libc::c_long, args: [libc::c_long; 6]) -> io::Result<libc::c_long> {
        let [a, b, c, d, e, f] = args;
        // SAFETY: the calls below pass no pointer the kernel would write to.
        match unsafe { libc::syscall(number, a, b, c, d, e, f) } {
            -1 => Err(io::Error::last_os_error()),
            // A copy of this process that nobody waits for: it must not go on with the test.
            // SAFETY: ends it.
            0 if number == libc::SYS_fork => unsafe { libc::_exit(0) },
            done => Ok(done),
        }
    }

    #[test]
    fn it_reaches_no_file_no_network_and_no_other_process() {
        if std::env::var_os(PART).is_none() {
            let test = "it_reaches_no_file_no_network_and_no_other_process";
            let (status, said) = in_a_copy(test, "all");
            assert!(
                status.success() && said.contains("1 passed"),
                "{status}: {said}"
            );
            return;
        }
        let (mut from, mut to) = io::pipe().unwrap();
        to.write_all(b"x").unwrap();
        let parent = std::os::unix::process::parent_id().into();
        let own = std::process::id().into();
        let mut check = move || {
            refused("reading a file", std::fs::read("/proc/self/status"));
            refused("listing a folder", std::fs::read_dir("/"));
            refused("removing a file", std::fs::remove_file("/nonexistent"));
            refused("the network", std::net::UdpSocket::bind("127.0.0.1:0"));
            refused("a socket", UnixStream::pair());
            refused("another pipe, to read", from.read(&mut [0]));
            refused("another pipe, to write", to.write(b"x"));
            let exec = libc::c_long::from(libc::PROT_READ | libc::PROT_EXEC);
            let map = libc::c_long::from(libc::MAP_PRIVATE | libc::MAP_ANONYMOUS);
            for (what, number, args) in [
                ("another process", libc::SYS_fork, [0; 6]),
                ("another program", libc::SYS_execve, [0; 6]),
                (
                    "a signal to the engine",
                    libc::SYS_kill,
                    [parent, 0, 0, 0, 0, 0],
                ),
                (
                    "one to its thread",
                    libc::SYS_tgkill,
                    [parent, parent, 0, 0, 0, 0],
                ),
                (
                    "the engine's memory",
                    libc::SYS_process_vm_readv,
                    [parent, 0, 0, 0, 0, 0],
                ),
                ("new code", libc::SYS_mmap, [0, 4096, exec, map, -1, 0]),
                (
                    "code of its data",
                    libc::SYS_mprotect,
                    [0, 0, exec, 0, 0, 0],
                ),
                ("io_uring", libc::SYS_io_uring_setup, [0; 6]),
                // The same calls under the numbers of the x32 ABI.
                ("x32", 0x4000_0000 | libc::SYS_getpid, [0; 6]),
            ] {
                refused(what, call(number, args));
            }
            // And what it does need still works.
            assert_eq!(call(libc::SYS_tgkill, [own, own, 0, 0, 0, 0]).unwrap(), 0);
            assert_eq!(io::stdin().read(&mut [0]).unwrap(), 0);
            assert_eq!(
                vec![1u8; 64 << 20].iter().filter(|b| **b == 1).count(),
                64 << 20
            );
        };
        // A thread that is there already when the filter goes on is behind it too: one that was not
        // would do for the other what that one can't.
        let (locked, wait) = mpsc::channel::<()>();
        std::thread::scope(|s| {
            let there_before = s.spawn(move || {
                wait.recv().unwrap();
                check();
            });
            lock_down().unwrap();
            locked.send(()).unwrap();
            there_before.join().unwrap();
        });
        refused("reading a file", std::fs::read("/proc/self/status"));
    }

    /// The engine tells a script's crash from anything else by the signal (`Scripts::ended`), and
    /// both ways to die take a few calls more.
    #[test]
    fn a_crash_still_ends_it_by_its_signal() {
        let Ok(part) = std::env::var(PART) else {
            for (part, signal) in [("abort", libc::SIGABRT), ("fault", libc::SIGSEGV)] {
                let (status, said) = in_a_copy("a_crash_still_ends_it_by_its_signal", part);
                assert_eq!(status.signal(), Some(signal), "{part}: {status}: {said}");
            }
            return;
        };
        // SAFETY: only for no core dump, and no crash notice on the desktop.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
        lock_down().unwrap();
        if part == "abort" {
            std::process::abort();
        }
        // SAFETY: none, on purpose.
        unsafe { std::ptr::without_provenance_mut::<u8>(1).write_volatile(1) };
    }
}
