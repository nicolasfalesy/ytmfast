//! YouTube's player script runs in a process of its own, so a script that never stops, or takes
//! its process down, costs one song its own solve and the engine nothing. Nothing here uses the
//! network.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ytmfast::error::Error;
use ytmfast::solver::{ChallengeKind, Solver};

const BAD: &str = "0000000a";
const GOOD: &str = "0000000b";

/// A solver whose disk cache holds two prepared players: `bad` as `BAD`, and one whose `n` answer
/// is the challenge reversed as `GOOD`. And the program its process runs: a link of its own, so
/// the process can be told from another test's, under a name the laptop's crash watcher skips.
fn solver_with(bad: &str) -> (tempfile::TempDir, PathBuf, Solver) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let program = dir.path().join("omarchy-crash-ytmfast");
    std::fs::hard_link(env!("CARGO_BIN_EXE_ytmfast"), &program).unwrap();
    let players = dir.path().join("players");
    std::fs::create_dir(&players).unwrap();
    std::fs::write(players.join(format!("{BAD}.js")), bad).unwrap();
    std::fs::write(
        players.join(format!("{GOOD}.js")),
        r#"_result.n = c => c.split("").reverse().join("");"#,
    )
    .unwrap();
    let solver = Solver::with_program(dir.path().to_path_buf(), program.clone());
    (dir, program, solver)
}

/// `player`'s `n` answer to "abc". Fails the test when there is none after 30 s, and ends the
/// process then: it would spin on.
async fn n(solver: &Solver, program: &Path, player: &str) -> Result<String, Error> {
    let abc = ["abc".into()];
    let solve = solver.solve(player, None, ChallengeKind::N, &abc);
    match tokio::time::timeout(Duration::from_secs(30), solve).await {
        Ok(answers) => Ok(answers?["abc"].clone()),
        Err(_) => {
            for pid in children(program) {
                signal(pid, libc::SIGKILL);
            }
            panic!("no answer for {player} after 30 s");
        }
    }
}

/// The process itself, with no solver around it.
fn solve_player() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ytmfast"));
    command
        .arg("solve-player")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    command
}

fn signal(pid: i32, signal: i32) {
    // SAFETY: signals this test's own child.
    unsafe { libc::kill(pid, signal) };
}

/// This test process's children that run `program`.
fn children(program: &Path) -> Vec<i32> {
    let own = std::process::id().to_string();
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|e| {
            let args = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
            args.split(|b| *b == 0).next() == Some(program.as_os_str().as_bytes())
        })
        .filter(|e| {
            let status = std::fs::read_to_string(e.path().join("status")).unwrap_or_default();
            status
                .lines()
                .any(|l| l.strip_prefix("PPid:").is_some_and(|p| p.trim() == own))
        })
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect()
}

/// The one process of `program`, once it is another than `before`.
async fn next_process(program: &Path, before: i32) -> i32 {
    let start = Instant::now();
    loop {
        match children(program)[..] {
            [pid] if pid != before => return pid,
            _ => assert!(start.elapsed() < Duration::from_secs(10), "none started"),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const TOO_LONG: &str = "stream failed: the challenge solver took over 5 s";

/// Each of these escaped a limit kept inside the process: QuickJS's own code catches the cut and
/// goes on, or never asks whether to stop, or aborts.
#[tokio::test]
async fn a_script_that_never_stops_is_ended_and_the_next_song_solves() {
    let full_heap = "const a = new Array(2e6).fill(0), s = 'abcdefghijkl'; \
                     try { for (let i = 0; ; i++) a[i] = s.slice(0, 8); } catch {}";
    let mut scripts = tokio::task::JoinSet::new();
    for body in [
        "for (;;) {}".to_string(),
        "for (;;) try { for (;;); } catch {}".into(),
        "for (;;) new Promise(() => { for (;;); })".into(),
        "[].reverse.call({ length: 2 ** 53 - 1 })".into(),
        "[].sort.call({ length: 2 ** 53 - 1 })".into(),
        "const s = new DisposableStack(); for (let i = 0; i < 1e5; i++) s.defer(() => {}); \
         s.defer(() => { for (;;); }); s.dispose(); for (;;);"
            .into(),
        format!("{full_heap} for (;;) try {{ for (;;); }} catch {{}}"),
        format!("(async () => {{ {full_heap} for (;;); }})(); for (;;);"),
    ] {
        scripts.spawn(async move {
            let bad = format!("_result.n = c => {{ {body}; return c; }};");
            let (_dir, program, solver) = solver_with(&bad);
            let start = Instant::now();
            // The script's own fault (`StreamFailed`), so `Streams` remembers it and does not try
            // it on every song. The words tell the limit from a script that just throws.
            let failed = n(&solver, &program, BAD).await.unwrap_err();
            assert_eq!(failed.to_string(), TOO_LONG, "{body}");
            let took = start.elapsed();
            assert!(
                took >= Duration::from_secs(4),
                "too early, {took:?}: {body}"
            );
            assert!(took < Duration::from_secs(10), "{took:?}: {body}");
            let next = n(&solver, &program, GOOD).await;
            assert_eq!(next.unwrap(), "cba", "after {body}");
        });
    }
    // One that never even finishes loading.
    scripts.spawn(async {
        let (_dir, program, solver) = solver_with("for (;;);");
        let failed = n(&solver, &program, BAD).await.unwrap_err();
        assert_eq!(failed.to_string(), TOO_LONG);
        assert_eq!(n(&solver, &program, GOOD).await.unwrap(), "cba");
    });
    while let Some(done) = scripts.join_next().await {
        done.unwrap();
    }
}

/// Work a script leaves for later (when it loads, or when it answers) runs after the reply, in the
/// same process, so the player stays loaded. Work without an end is ended as well.
#[tokio::test]
async fn work_left_for_later_runs_after_the_answer() {
    let (_dir, program, solver) = solver_with(
        "let ran = 0; queueMicrotask(() => { ran++; throw 1; }); queueMicrotask(() => ran++); \
         _result.n = c => { queueMicrotask(() => ran++); return String(ran); };",
    );
    assert_eq!(n(&solver, &program, BAD).await.unwrap(), "0");
    assert_eq!(n(&solver, &program, BAD).await.unwrap(), "3");

    let endless = "(function again() { Promise.resolve().then(again); })();";
    for script in [
        format!("_result.n = c => {{ {endless} return 'ok'; }};"),
        format!("{endless} _result.n = c => 'ok';"),
    ] {
        let (_dir, program, solver) = solver_with(&script);
        // An answer that waited for the rest would never come.
        assert_eq!(n(&solver, &program, BAD).await.unwrap(), "ok");
        assert_eq!(n(&solver, &program, GOOD).await.unwrap(), "cba");
    }
}

/// An answer too long for the pipe is the script's fault too, in its value or in its error.
#[tokio::test]
async fn an_answer_too_long_for_the_pipe_is_refused() {
    for body in ["return 'x'.repeat(2e6)", "throw new Error('x'.repeat(2e6))"] {
        let (_dir, program, solver) = solver_with(&format!("_result.n = c => {{ {body}; }};"));
        let failed = n(&solver, &program, BAD).await.unwrap_err().to_string();
        assert!(
            failed.starts_with("stream failed: challenge solver: ") && failed.len() < 300,
            "{failed}"
        );
        assert_eq!(n(&solver, &program, GOOD).await.unwrap(), "cba");
    }
}

#[tokio::test]
async fn the_process_is_kept_replaced_when_it_dies_and_gone_with_the_solver() {
    let (_dir, program, solver) = solver_with("_result.n = c => { for (;;); };");
    assert!(
        children(&program).is_empty(),
        "started before there is anything to solve"
    );
    assert_eq!(n(&solver, &program, GOOD).await.unwrap(), "cba");
    let first = next_process(&program, 0).await;
    // Longer than the limit of a call: waiting for the next song is not limited.
    tokio::time::sleep(Duration::from_millis(5500)).await;
    assert_eq!(n(&solver, &program, GOOD).await.unwrap(), "cba");
    assert_eq!(children(&program), [first], "kept for the next song");

    // Ended from outside between songs (out of memory, say): the next song doesn't notice.
    signal(first, libc::SIGKILL);
    // SAFETY: waits for this test's own child to end, and leaves it to the solver to reap; the
    // info is plain data the kernel fills.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let flags = libc::WEXITED | libc::WNOWAIT;
        assert_eq!(
            libc::waitid(libc::P_PID, first as libc::id_t, &mut info, flags),
            0
        );
    }
    assert_eq!(n(&solver, &program, GOOD).await.unwrap(), "cba");
    let mut process = next_process(&program, first).await;

    // Ended in the middle of a call: a crash is the script's doing, a kill is not. (Not SIGSEGV:
    // Rust's runtime lets one that was sent, not caused, pass.)
    for (how, message) in [
        (libc::SIGABRT, "stream failed: the challenge solver crashed"),
        (libc::SIGSYS, "stream failed: the challenge solver crashed"),
        (
            libc::SIGKILL,
            "internal error: the challenge solver stopped",
        ),
    ] {
        // `BAD` replaces the kept player, so it runs in a process of its own.
        let end_it = async { signal(next_process(&program, process).await, how) };
        let (ended, ()) = tokio::join!(n(&solver, &program, BAD), end_it);
        assert_eq!(ended.unwrap_err().to_string(), message);
        assert_eq!(n(&solver, &program, GOOD).await.unwrap(), "cba");
        process = next_process(&program, 0).await;
    }

    drop(solver);
    let start = Instant::now();
    while !children(&program).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5), "left behind");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The filter itself is tested where it is (`solver::lockdown`). This is that the process puts it
/// on, both threads of it, before it is sent anything.
#[test]
fn the_process_is_locked_down_before_its_first_script() {
    /// How many filters the thread of this `/proc` folder is behind. A container has some already.
    fn filters(thread: &Path) -> Option<u32> {
        let status = std::fs::read_to_string(thread.join("status")).ok()?;
        let count = status
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp_filters:"));
        count.unwrap().trim().parse().ok()
    }
    let mut child = solve_player().spawn().unwrap();
    let own = filters(Path::new("/proc/self")).unwrap();
    let threads = format!("/proc/{}/task", child.id());
    let start = Instant::now();
    loop {
        let on: Vec<_> = std::fs::read_dir(&threads)
            .unwrap()
            .map(|t| filters(&t.unwrap().path()))
            .collect();
        if on == [Some(own + 1); 2] {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{own}: {on:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

/// What a script that got out of QuickJS could read in the process's own memory and send out: no
/// more of the engine's settings than the time zone.
#[tokio::test]
async fn the_process_gets_none_of_the_engines_settings() {
    let (dir, _, _) = solver_with("");
    let program = dir.path().join("env");
    // Not written here: another test's process, started while it is open, makes running it fail.
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/write-env.sh");
    std::os::unix::fs::symlink(script, &program).unwrap();
    let solver = Solver::with_program(dir.path().to_path_buf(), program.clone());
    n(&solver, &program, GOOD).await.unwrap_err();
    let got = std::fs::read_to_string(program.with_extension("txt")).unwrap();
    let names: Vec<&str> = got.lines().filter_map(|l| l.split('=').next()).collect();
    assert!(names.contains(&"TZ"), "{got}");
    // The shell makes these itself.
    let shell = ["PWD", "SHLVL", "_"];
    assert!(
        names.iter().all(|n| *n == "TZ" || shell.contains(n)),
        "{got}"
    );
}

/// Without the filter it runs no script at all: the song goes to yt-dlp.
#[test]
fn a_process_that_cant_be_locked_down_runs_no_script() {
    use seccompiler::{SeccompAction, SeccompFilter};
    let no_filters: seccompiler::BpfProgram = SeccompFilter::new(
        [(libc::SYS_seccomp, Vec::new())].into(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        std::env::consts::ARCH.try_into().unwrap(),
    )
    .unwrap()
    .try_into()
    .unwrap();
    let mut command = solve_player();
    // SAFETY: two system calls between fork and exec, on a program made before.
    unsafe {
        command.pre_exec(move || {
            seccompiler::apply_filter(&no_filters).map_err(|_| std::io::ErrorKind::Other.into())
        })
    };
    let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
    // It may be gone before it is asked.
    let _ = child.stdin.take().unwrap().write_all(b"[\"Load\",0]\n");
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(out.stdout.is_empty(), "it answered");
    assert!(said.contains("could not be locked down"), "{said}");
}

/// A script's dates are in the user's time zone, as in the runtimes yt-dlp uses. The zone is a
/// file, which the process has to read before the filter goes on.
#[test]
fn a_script_has_the_local_time_zone() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // A zone file with no changes, one zone, 5 hours behind, called "XYZ".
    let mut zone = b"TZif".to_vec();
    zone.extend([0; 16]);
    for count in [0, 0, 0, 0, 1, 4_i32] {
        zone.extend(count.to_be_bytes());
    }
    zone.extend((-5 * 3600_i32).to_be_bytes());
    zone.extend(b"\0\0XYZ\0");
    let file = dir.path().join("zone");
    std::fs::write(&file, zone).unwrap();

    let mut child = solve_player()
        .env("TZ", format!(":{}", file.display()))
        .spawn()
        .unwrap();
    let player = "_result.n = c => String(new Date(0).getTimezoneOffset());";
    let mut calls = child.stdin.take().unwrap();
    write!(calls, "[\"Load\",{}]\n{player}", player.len()).unwrap();
    writeln!(calls, r#"[{{"Answer":[["N",["abc"]]]}},0]"#).unwrap();
    // It answers both and ends.
    drop(calls);
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains(r#"{"abc":"300"}"#), "{said}");
}

/// Ours, not the player's: nothing is remembered against it.
#[tokio::test]
async fn a_process_that_does_not_start_is_an_internal_error() {
    for program in ["/nonexistent/ytmfast", "/bin/false"] {
        let (dir, _, _) = solver_with("");
        let solver = Solver::with_program(dir.path().to_path_buf(), program.into());
        let failed = n(&solver, Path::new(program), GOOD).await.unwrap_err();
        assert_eq!(failed.code(), "internal", "{program}: {failed}");
    }
}

/// A player the prep doesn't know goes whole through the scripts, and what they make of it is kept
/// on disk for the next song.
#[tokio::test]
async fn a_whole_player_goes_through_the_process() {
    // Its strings sit in one table, so the prep finds no URL builder (see the unit test).
    let player = r#"var _yt_player = {};
(function (g) {
    var window = this;
    var T = "q}w}set}alr}yes}n}s}get}clone".split("}");
    function X(u) { this.m = {}; }
    X.prototype.set = function (k, v) { this.m[k] = v; };
    X.prototype.get = function (k) { return this.m[k]; };
    X.prototype.go = function () { if (this.m.n) this.m.n = this.m.n.split("").reverse().join(""); };
    function U(a, b, c) {
        a = new X(a, !0);
        a[T[2]](T[3], T[4]);
        c && a.set(b, decodeURIComponent(c).slice(1));
        return a;
    }
})(_yt_player);"#;
    let (dir, _, solver) = solver_with("");
    for code in [Some(player), None] {
        let answers = solver
            .solve("0000000c", code, ChallengeKind::N, &["abc".into()])
            .await
            .unwrap();
        assert_eq!(answers["abc"], "cba");
        assert!(dir.path().join("players/0000000c.js").exists());
    }
}

/// The limit is a signal, which does nothing in a process that was started with it blocked or
/// ignored.
#[test]
fn the_limit_holds_however_the_engine_was_started() {
    let mut command = solve_player();
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            let mut alarm: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut alarm);
            libc::sigaddset(&mut alarm, libc::SIGALRM);
            libc::sigprocmask(libc::SIG_BLOCK, &alarm, std::ptr::null_mut());
            libc::signal(libc::SIGALRM, libc::SIG_IGN);
            Ok(())
        })
    };
    let mut child = command.stdout(Stdio::null()).spawn().unwrap();
    // Kept open: closing it would end the process as well.
    let mut calls = child.stdin.take().unwrap();
    calls.write_all(b"[\"Load\",8]\nfor(;;);").unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(20) {
            child.kill().unwrap();
            panic!("not ended");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.signal(), Some(libc::SIGALRM), "{status}");
}

/// When the engine ends without a goodbye, the pipe closes and the process goes too.
#[test]
fn the_process_ends_when_its_pipe_closes() {
    let mut child = solve_player().spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none(), "it did not wait");
    drop(child.stdin.take());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(5) {
            child.kill().unwrap();
            panic!("still there");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "{status}");
}
