//! The player prep runs in a process of its own: its parser recurses on the native stack, with
//! no limit of its own, and a stack overflow cannot be caught. Nothing here uses the network.

use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use ytmfast::solver::{ChallengeKind, ChallengeSolver, Solver};

/// A whole player, in miniature: its `n` answer is the challenge reversed.
fn player(extra: &str) -> String {
    format!(
        r#"var _yt_player = {{}};
(function (g) {{
    var window = this;
    g.U = function (a, b, c) {{
        this.q = {{ n: null, s: c }};
        this.set = function (k, v) {{ this.q[k] = v; }};
        this.get = function (k) {{ return this.q[k]; }};
    }};
    g.U.prototype.go = function () {{ this.q.n = this.q.n.split("").reverse().join(""); }};
    g.mk = function (a, b, c) {{ var u = new g.U(a, b, c); u.set("alr", "yes"); return u; }};
    {extra}
}})(_yt_player);
"#
    )
}

/// Scripts that nest far deeper than any stack here holds, most of them without a bracket.
fn too_deep() -> Vec<(&'static str, String)> {
    let n = 300_000;
    vec![
        (
            "arrays",
            format!("g.x = {}{};", "[".repeat(n), "]".repeat(n)),
        ),
        ("not", format!("g.x = {}1;", "!".repeat(n))),
        ("assign", format!("{}1;", "a=".repeat(n))),
        ("ternary", format!("g.x = {}1;", "a?1:".repeat(n))),
        ("if", format!("{}a;", "if(1)".repeat(n))),
        ("else if", format!("{}a;", "if(1)a;else ".repeat(n))),
        ("arrows", format!("g.x = {}1;", "a=>".repeat(n))),
        ("new", format!("g.x = {}a;", "new ".repeat(n))),
        ("power", format!("g.x = {}1;", "a**".repeat(n))),
    ]
}

/// One of these tests at a time: a copy still open for writing in one can be inherited by the
/// other's child for a moment, and running it then fails with "Text file busy".
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The program under a name the laptop's crash watcher skips: these tests make it crash.
fn program(dir: &Path) -> std::path::PathBuf {
    let copy = dir.join("omarchy-crash-ytmfast");
    std::fs::copy(env!("CARGO_BIN_EXE_ytmfast"), &copy).unwrap();
    copy
}

/// No core dump of this test either, should the engine's own process ever take the overflow.
fn no_core_dump() {
    // SAFETY: sets one flag of this process; no pointers.
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) };
}

#[tokio::test]
async fn the_engine_outlives_scripts_nested_deeper_than_the_stack() {
    let _turn = ONE_AT_A_TIME.lock().await;
    no_core_dump();
    let tmp = tempfile::tempdir().unwrap();
    let solver = Solver::with_prep_program(tmp.path().join("cache"), program(tmp.path()));
    for (i, (name, script)) in too_deep().into_iter().enumerate() {
        eprintln!("{name}");
        solver.prepare(&format!("deadbee{i}"), player(&script));
        // The same thread answers this one after it: gone if the script ended the process.
        let code = player("");
        let answers = solver
            .solve(
                &format!("cafe000{i}"),
                Some(&code),
                ChallengeKind::N,
                &["abc".into()],
            )
            .await
            .unwrap();
        assert_eq!(answers["abc"], "cba", "after {name}");
    }
}

fn prep(program: &Path, script: &str) -> Output {
    let mut child = Command::new(program)
        .arg("prep-player")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(script.as_bytes()).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

#[test]
fn the_child_answers_refuses_or_dies_without_a_core_dump() {
    let _turn = ONE_AT_A_TIME.blocking_lock();
    let tmp = tempfile::tempdir().unwrap();
    let program = program(tmp.path());

    // Real players nest a few hundred brackets deep.
    let deep = format!("var d = {}1{};", "[".repeat(300), "]".repeat(300));
    let known = prep(&program, &player(&deep));
    assert!(known.status.success(), "{:?}", known.status);
    let text = String::from_utf8(known.stdout).unwrap();
    assert!(text.contains(&deep) && text.contains("_result.n = "));

    let unknown = prep(&program, "not a player");
    assert_eq!(unknown.status.code(), Some(3));
    assert!(unknown.stdout.is_empty());

    let script = player(&format!("g.x = {}1;", "!".repeat(300_000)));
    let over = prep(&program, &script);
    assert!(over.status.signal().is_some(), "{:?}", over.status);
    assert!(!over.status.core_dumped());
}
