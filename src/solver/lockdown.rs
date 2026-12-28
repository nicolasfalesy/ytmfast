//! What the process that runs YouTube's player script may ask of the kernel: memory, its two
//! pipes, its messages, its time limit, the clock, random bytes and its own end. No file, no
//! network, no other program or process.
//!
//! QuickJS gives a script none of those, so this is for the day a bug in QuickJS lets one run
//! machine code of its own (RUSTSEC-2026-0709 was that kind). Without a filter that code could do
//! whatever the user can: read their files and send them anywhere. With it, it can use up the
//! processor and the memory, and send the engine a wrong answer.
//!
//! shortcut: it can also switch off its time limit and send none, and then no song is solved until
//! the process is ended. A limit on the engine's side too, if one is ever seen to do that.
//!
//! A call that is not on the list answers "not implemented" (ENOSYS), as from a kernel too old for
//! it. That is what glibc has a way round for, should a newer one try a call that is not here.
//! Only a call as another architecture (32-bit code) ends the process, with SIGSYS.

use std::collections::BTreeMap;

use seccompiler::{
    BackendError, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
    SeccompFilter, SeccompRule, TargetArch,
};

/// Puts the process, every thread of it, behind the filter. For good: it can't be taken off.
pub(super) fn lock_down() -> Result<(), String> {
    // glibc reads the time zone's file at the first date a script asks for. From here on it can't,
    // and dates would be in UTC, so it does so now.
    // SAFETY: reads the environment, which no other thread changes: the main one waits for this one.
    unsafe { libc::tzset() };
    let filter = filter().map_err(|e| e.to_string())?;
    seccompiler::apply_filter_all_threads(&filter).map_err(|e| e.to_string())
}

fn filter() -> Result<BpfProgram, BackendError> {
    use SeccompCmpOp::{Eq, MaskedEq};
    // Argument `arg`, an int, passes `test` against `value`.
    let check = |arg: u8, test: SeccompCmpOp, value: u32| {
        SeccompCondition::new(arg, SeccompCmpArgLen::Dword, test, value.into())
    };
    let only = |arg, value| SeccompRule::new(vec![check(arg, Eq, value)?]);
    // No new machine code: what gets out of QuickJS has only the code that is here to work with.
    let not_code = || check(2, MaskedEq(libc::PROT_EXEC as u64), 0);
    // And no file that whoever started the engine left open in it.
    let no_file = check(4, Eq, u32::MAX)?;
    let mut allowed = BTreeMap::from([
        (
            libc::SYS_mmap,
            vec![SeccompRule::new(vec![not_code()?, no_file])?],
        ),
        (
            libc::SYS_mprotect,
            vec![SeccompRule::new(vec![not_code()?])?],
        ),
        (libc::SYS_read, vec![only(0, 0)?]),
        // Replies, and messages. glibc writes its own ("free(): invalid pointer") with `writev`.
        (libc::SYS_write, vec![only(0, 1)?, only(0, 2)?]),
        (libc::SYS_writev, vec![only(0, 2)?]),
        // How `abort` ends its own process.
        (libc::SYS_tgkill, vec![only(0, std::process::id())?]),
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
        // Random seeds: Rust's maps, and QuickJS, which makes no context without one.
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
        SeccompAction::Errno(libc::ENOSYS as u32),
        SeccompAction::Allow,
        TargetArch::try_from(std::env::consts::ARCH)?,
    )?
    .try_into()
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, ExitStatus, Stdio};
    use std::sync::mpsc;

    use super::lock_down;

    /// The filter holds for a whole process and for good, so what needs it on runs in a copy of
    /// this test program, where this says which part of the test to run.
    const PART: &str = "YTMFAST_TEST_LOCKED_DOWN";

    /// Runs `part` of `test` in a process of its own, and says how that ended.
    fn in_a_copy(test: &str, part: &str) -> (ExitStatus, String) {
        let mut copy = Command::new(std::env::current_exe().unwrap());
        copy.args(["--exact", "--nocapture"])
            .arg(format!("solver::lockdown::tests::{test}"))
            .env(PART, part)
            .stdin(Stdio::null());
        // A copy that goes wrong can wait, or fault, for ever.
        // SAFETY: one async-signal-safe call between fork and exec.
        unsafe {
            copy.pre_exec(|| {
                libc::alarm(60);
                Ok(())
            })
        };
        let out = copy.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        (out.status, said.into_owned())
    }

    /// Fails the test unless the filter refused `done`.
    fn refused<T>(what: &str, done: io::Result<T>) {
        let refused = matches!(&done, Err(e) if e.raw_os_error() == Some(libc::ENOSYS));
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
            let shared = libc::MAP_SHARED.into();
            let dont_need = libc::MADV_DONTNEED.into();
            let open = from.as_raw_fd().into();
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
                (
                    "an open file",
                    libc::SYS_mmap,
                    [0, 4096, 1, shared, open, 0],
                ),
                ("new code", libc::SYS_mmap, [0, 4096, exec, map, -1, 0]),
                (
                    "code of its data",
                    libc::SYS_mprotect,
                    [0, 0, exec, 0, 0, 0],
                ),
                ("io_uring", libc::SYS_io_uring_setup, [0; 6]),
            ] {
                refused(what, call(number, args));
            }
            // And what it does need still works. glibc says nothing when it can't give memory back.
            let data = libc::c_long::from(libc::PROT_READ | libc::PROT_WRITE);
            let page = call(libc::SYS_mmap, [0, 4096, data, map, -1, 0]).unwrap();
            for (what, number, args) in [
                (
                    "madvise",
                    libc::SYS_madvise,
                    [page, 4096, dont_need, 0, 0, 0],
                ),
                ("munmap", libc::SYS_munmap, [page, 4096, 0, 0, 0, 0]),
                (
                    "a signal to itself",
                    libc::SYS_tgkill,
                    [own, own, 0, 0, 0, 0],
                ),
            ] {
                assert_eq!(call(number, args).unwrap(), 0, "{what}");
            }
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
    /// the ways to die take a few calls more.
    #[test]
    fn a_crash_still_ends_it_by_its_signal() {
        let Ok(part) = std::env::var(PART) else {
            for (part, signal, message) in [
                ("bad free", libc::SIGABRT, "free(): invalid"),
                ("bad write", libc::SIGSEGV, ""),
                #[cfg(target_arch = "x86_64")]
                ("32-bit call", libc::SIGSYS, ""),
            ] {
                let (status, said) = in_a_copy("a_crash_still_ends_it_by_its_signal", part);
                assert_eq!(status.signal(), Some(signal), "{part}: {status}: {said}");
                assert!(said.contains(message), "{part}: {said}");
            }
            return;
        };
        // SAFETY: only for no core dump, and no crash notice on the desktop.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
        lock_down().unwrap();
        let mut not_from_malloc = [0_usize; 8];
        // SAFETY: none, on purpose: each is to end the process.
        unsafe {
            match &part[..] {
                "bad free" => libc::free(not_from_malloc.as_mut_ptr().add(2).cast()),
                "bad write" => std::ptr::without_provenance_mut::<u8>(1).write_volatile(1),
                // `getpid`, by the way in for 32-bit programs, which has numbers of its own.
                #[cfg(target_arch = "x86_64")]
                "32-bit call" => std::arch::asm!("int 0x80", inout("eax") 20 => _),
                other => panic!("no such part: {other}"),
            }
        }
        panic!("it went on");
    }
}
