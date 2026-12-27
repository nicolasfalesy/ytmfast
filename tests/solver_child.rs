//! YouTube's player script runs in a process of its own, so a script that never stops, or takes
//! its process down, costs one song its own solve and the engine nothing. Nothing here uses the
//! network.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use ytmfast::error::Error;
use ytmfast::solver::{ChallengeKind, Solver};

const BAD: &str = "0000000a";
const GOOD: &str = "0000000b";

/// The program under a name the laptop's crash watcher skips: these tests make it crash. One copy
/// for all, made before any of them starts it: a copy still open for writing can be inherited by
/// another test's child for a moment, and running it then fails with "Text file busy".
static PROGRAM: LazyLock<(tempfile::TempDir, PathBuf)> = LazyLock::new(|| {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("omarchy-crash-ytmfast");
    std::fs::copy(env!("CARGO_BIN_EXE_ytmfast"), &copy).unwrap();
    (dir, copy)
});

/// A solver whose disk cache holds two prepared players: `bad` as `BAD`, and one whose `n` answer
/// is the challenge reversed as `GOOD`.
fn solver_with(bad: &str, program: &Path) -> (tempfile::TempDir, Solver) {
    let cache = tempfile::tempdir().unwrap();
    let players = cache.path().join("players");
    std::fs::create_dir(&players).unwrap();
    std::fs::write(players.join(format!("{BAD}.js")), bad).unwrap();
    std::fs::write(
        players.join(format!("{GOOD}.js")),
        r#"_result.n = c => c.split("").reverse().join("");"#,
    )
    .unwrap();
    let solver = Solver::with_program(cache.path().to_path_buf(), program.to_path_buf());
    (cache, solver)
}

async fn n(solver: &Solver, player: &str) -> Result<String, Error> {
    let answers = solver
        .solve(player, None, ChallengeKind::N, &["abc".into()])
        .await?;
    Ok(answers["abc"].clone())
}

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
        "const s = new DisposableStack(); for (let i = 0; i < 1e6; i++) s.defer(() => {}); \
         s.defer(() => { for (;;); }); s.dispose(); for (;;);"
            .into(),
        format!("{full_heap} for (;;) try {{ for (;;); }} catch {{}}"),
        format!("(async () => {{ {full_heap} for (;;); }})(); for (;;);"),
    ] {
        scripts.spawn(async move {
            let bad = format!("_result.n = c => {{ {body}; return c; }};");
            let (_cache, solver) = solver_with(&bad, &PROGRAM.1);
            let start = Instant::now();
            let failed = n(&solver, BAD).await.unwrap_err();
            let took = start.elapsed();
            // The script's own fault, so `Streams` remembers it and does not try it on every song.
            assert_eq!(failed.code(), "stream_failed", "{failed}: {body}");
            assert!(took < Duration::from_secs(10), "{took:?}: {body}");
            assert_eq!(n(&solver, GOOD).await.unwrap(), "cba", "after {body}");
        });
    }
    // One that never even finishes loading.
    scripts.spawn(async {
        let (_cache, solver) = solver_with("for (;;);", &PROGRAM.1);
        assert_eq!(n(&solver, BAD).await.unwrap_err().code(), "stream_failed");
        assert_eq!(n(&solver, GOOD).await.unwrap(), "cba");
    });
    while let Some(done) = scripts.join_next().await {
        done.unwrap();
    }
}

/// Work a script leaves for later (when it loads, or when it answers) runs after the reply, in the
/// same process, so the player stays loaded. Work without an end is ended as well.
#[tokio::test]
async fn work_left_for_later_runs_after_the_answer() {
    let (_cache, solver) = solver_with(
        "let ran = 0; queueMicrotask(() => { ran++; throw 1; }); queueMicrotask(() => ran++); \
         _result.n = c => { queueMicrotask(() => ran++); return String(ran); };",
        &PROGRAM.1,
    );
    assert_eq!(n(&solver, BAD).await.unwrap(), "2");
    assert_eq!(n(&solver, BAD).await.unwrap(), "3");

    let (_cache, solver) = solver_with(
        "_result.n = c => { (function again() { Promise.resolve().then(again); })(); return 'ok'; };",
        &PROGRAM.1,
    );
    let start = Instant::now();
    assert_eq!(n(&solver, BAD).await.unwrap(), "ok");
    assert!(start.elapsed() < Duration::from_secs(3), "it waited");
    assert_eq!(n(&solver, GOOD).await.unwrap(), "cba");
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

#[tokio::test]
async fn the_process_is_kept_replaced_when_it_dies_and_gone_with_the_solver() {
    // A name of its own, so its process can be told from the other tests'.
    let program = PROGRAM.0.path().join("omarchy-crash-ytmfast-kept");
    std::fs::hard_link(&PROGRAM.1, &program).unwrap();
    let (_cache, solver) = solver_with("_result.n = c => { for (;;); };", &program);
    assert!(
        children(&program).is_empty(),
        "started before there is anything to solve"
    );

    assert_eq!(n(&solver, GOOD).await.unwrap(), "cba");
    let [first] = children(&program)[..] else {
        panic!("not one process: {:?}", children(&program));
    };
    assert_eq!(n(&solver, GOOD).await.unwrap(), "cba");
    assert_eq!(children(&program), [first], "kept for the next song");

    // Ended from outside between songs (out of memory, say): the next song doesn't notice.
    // SAFETY: signals this test's own child.
    unsafe { libc::kill(first, libc::SIGKILL) };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(n(&solver, GOOD).await.unwrap(), "cba");
    let [second] = children(&program)[..] else {
        panic!("not one process: {:?}", children(&program));
    };
    assert_ne!(second, first);

    // Ended in the middle of a call: a crash is the script's doing, a kill is not.
    for (signal, code) in [
        (libc::SIGSEGV, "stream_failed"),
        (libc::SIGKILL, "internal"),
    ] {
        let end_it = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            for pid in children(&program) {
                // SAFETY: signals this test's own child.
                unsafe { libc::kill(pid, signal) };
            }
        };
        let (ended, ()) = tokio::join!(n(&solver, BAD), end_it);
        assert_eq!(ended.unwrap_err().code(), code);
        assert_eq!(n(&solver, GOOD).await.unwrap(), "cba");
    }

    drop(solver);
    let start = Instant::now();
    while !children(&program).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5), "left behind");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// When the engine ends without a goodbye, the pipe closes and the process goes too.
#[test]
fn the_process_ends_when_its_pipe_closes() {
    let mut child = Command::new(&PROGRAM.1)
        .arg("solve-player")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none(), "it did not wait");
    drop(child.stdin.take());
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "still there");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "{status}");
}
