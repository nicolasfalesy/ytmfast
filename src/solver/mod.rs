//! The challenge solver: yt-dlp's own `ejs` scripts in an embedded QuickJS.
//!
//! A stream link carries up to two challenges that only YouTube's player script can answer:
//! the `n` parameter (unsolved, the download is throttled to a crawl) and, for some formats,
//! the signature in a `signatureCipher` (unsolved, the link is refused). yt-dlp answers them by
//! running its `ejs` scripts (`assets/ejs`, yt-dlp-ejs 0.9.0, public domain) on the player
//! script in a JS runtime; this module does the same in QuickJS (`rquickjs`, which bundles
//! quickjs-ng), in a process of its own that is kept between songs (`child`).
//!
//! How the scripts are driven follows yt-dlp's `jsc/_builtin/ejs.py`: run `lib`, then
//! what they need from the runtime (`js::SHIM_JS`), then `core`, then call `jsc.default(data)`, where `data` is
//! `{type: "player", player, requests, output_preprocessed: true}` the first time a player
//! version is seen and `{type: "preprocessed", preprocessed_player, requests}` after that.
//! The preprocessed player (the player cut down to the two solver functions) is cached in
//! `players/{id}.js`, so a warm call skips parsing the whole 3 MB player.
//!
//! The kept player: `core`'s `preprocessed` mode runs the whole 4 MB preprocessed player
//! again on every call (`Function("_result", player)(...)` inside `jsc`), which cost 172 ms
//! per song (measured 2026-10-13, player 5203c085, one performance core). So warm calls skip
//! `jsc`: `js::GLUE_JS` runs the preprocessed player once, keeps the two functions it leaves in
//! `_result`, and answers later calls by calling them (well under a millisecond). Only one
//! version is kept; a new one replaces it. `prime` loads it ahead of the solve, while the
//! `player` request is still in flight, so even the first song doesn't wait for it.
//!
//! Sandbox: the context has the base objects plus a short list of intrinsics the scripts need
//! (see `Js::new`) and no module loader, and quickjs-libc's `std`/`os` modules are never added,
//! so the scripts have no file, network or OS access. Each call gets 5 s and the runtime 64 MiB,
//! except the one call per player version that preprocesses the whole player (`Call::Player`). A
//! script that takes longer ends its process, not the engine. And the kernel refuses that process
//! every file, socket and program (`lockdown`), should a script ever get out of QuickJS.
//!
//! Threading: a solve is a few hundred ms that must not stall the tokio runtime, and the process
//! takes one call at a time. So one thread talks to it for the `Solver`'s lifetime. Callers send
//! jobs over a channel and await a oneshot reply. The thread and the process end when the
//! `Solver` is dropped.

pub mod child;
mod js;
mod lockdown;
pub mod player_js;
pub mod prep;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::error::Error;
use child::{Call, Scripts};
use js::THREAD_STACK;

/// yt-dlp-ejs 0.9.0, unmodified: the same bytes as in PyPI's wheel (sha256 26645e3c...) and
/// in yt-dlp 2026.12.06, whose `vendor` list has their SHA3-512 hashes. Take the next release
/// whole too, and check `SHIM_JS`, `GLUE_JS` and `prep` against it.
/// Bundled so the solver needs nothing at run time and can't be swapped on disk.
const LIB_JS: &str = include_str!("../../assets/ejs/lib.min.js");
const CORE_JS: &str = include_str!("../../assets/ejs/core.min.js");
/// Their version, as its file has it (new line included): only ever compared with itself.
pub const EJS_VERSION: &str = include_str!("../../assets/ejs/VERSION");

/// A made-up `n` challenge, for checking that a prepared player answers at all.
const PROBE_N: &str = "ytmfastProbeN0123";

/// The two challenges a stream link can carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChallengeKind {
    /// The `n` query parameter: unsolved, YouTube throttles the download to a crawl.
    N,
    /// The `s` of a `signatureCipher`: unsolved, the link is refused.
    Sig,
}

impl ChallengeKind {
    /// The request `type` in the `jsc` protocol.
    fn as_str(self) -> &'static str {
        match self {
            ChallengeKind::N => "n",
            ChallengeKind::Sig => "sig",
        }
    }
}

/// Challenge in, answer out, for one kind.
pub type Answers = HashMap<String, String>;

/// What to solve: each kind with its challenges.
type Requests = Vec<(ChallengeKind, Vec<String>)>;

/// What `Streams` needs from a solver. `Solver` is the real one; tests fake it.
#[async_trait]
pub trait ChallengeSolver: Send + Sync {
    /// True when `player_id`'s preprocessed player is cached, so `solve_batch` can be called
    /// without the player code (which saves reading the 3 MB script).
    fn has_player(&self, player_id: &str) -> bool;

    /// Gets `player_id`'s cached preprocessed player ready ahead of a `solve_batch`, without
    /// waiting. Does nothing when it isn't cached (a cold solve needs the player code anyway).
    fn prime(&self, _player_id: &str) {}

    /// Preprocesses and loads a new player version ahead of its first solve, without waiting
    /// (the Rust `prep` only: `jsc`'s seconds of CPU are left to a real solve).
    fn prepare(&self, _player_id: &str, _player_code: String) {}

    /// Solves every request in one `jsc` call. The answers come back in the order of
    /// `requests`. `player_code` is only needed when `has_player` is false; without either the
    /// call fails. Any challenge left unanswered fails the whole call.
    ///
    /// Errors: `StreamFailed` only when the scripts failed on this player (a thrown error, a
    /// missing answer, the time or memory limit, a crash), which `Streams` remembers for the
    /// player version; `Internal` for our own faults (the solver gone, no player script given),
    /// which say nothing about the player and are not remembered.
    async fn solve_batch(
        &self,
        player_id: &str,
        player_code: Option<String>,
        requests: Vec<(ChallengeKind, Vec<String>)>,
    ) -> Result<Vec<Answers>, Error>;
}

/// The QuickJS solver. Cheap to create: the thread starts at once, the process with the JS runtime
/// only on the first call.
pub struct Solver {
    jobs: mpsc::Sender<Job>,
    players_dir: PathBuf,
}

enum Job {
    Solve {
        player_id: String,
        player_code: Option<String>,
        requests: Vec<(ChallengeKind, Vec<String>)>,
        reply: oneshot::Sender<Result<Vec<Answers>, Error>>,
    },
    /// Loads a cached preprocessed player (see `ChallengeSolver::prime`).
    Prime { player_id: String },
    /// Preprocesses a new one (see `ChallengeSolver::prepare`).
    Prepare {
        player_id: String,
        player_code: String,
    },
    /// Runs any code in the sandbox, for the sandbox tests.
    #[cfg(test)]
    Eval {
        code: String,
        reply: oneshot::Sender<Result<String, Error>>,
    },
}

impl Solver {
    /// A solver that caches preprocessed players in `{cache_dir}/players/` and runs everything in
    /// this process, with no time limit and no filter. A hostile player can end or hold it: for
    /// tests. The daemon uses `with_program`.
    pub fn new(cache_dir: PathBuf) -> Solver {
        Self::with_scripts(cache_dir, LIB_JS, CORE_JS)
    }

    /// `new`, with what a player script goes through in child processes: the prep of a new one
    /// (`prep::preprocess_in_child`) and the scripts (`child`). `program` is this same binary.
    pub fn with_program(cache_dir: PathBuf, program: PathBuf) -> Solver {
        Self::start(cache_dir, LIB_JS, CORE_JS, Some(program))
    }

    /// `new` with stand-in scripts, so tests can check the `jsc` protocol.
    fn with_scripts(cache_dir: PathBuf, lib: &'static str, core: &'static str) -> Solver {
        Self::start(cache_dir, lib, core, None)
    }

    fn start(
        cache_dir: PathBuf,
        lib: &'static str,
        core: &'static str,
        program: Option<PathBuf>,
    ) -> Solver {
        let players_dir = cache_dir.join("players");
        let (jobs, inbox) = mpsc::channel();
        let dir = players_dir.clone();
        std::thread::Builder::new()
            .name("ytmfast-solver".into())
            .stack_size(THREAD_STACK)
            .spawn(move || {
                let mut worker = Worker {
                    lib,
                    core,
                    scripts: None,
                    kept: None,
                    players_dir: dir,
                    program,
                };
                // Ends when every `Sender` is gone, that is when the `Solver` is dropped.
                while let Ok(job) = inbox.recv() {
                    worker.run(job);
                }
            })
            .expect("the solver thread should start");
        Solver { jobs, players_dir }
    }

    /// Solves `challenges` of one `kind` for player `player_id`. A shortcut for one-kind
    /// callers; `solve_batch` answers both kinds in one call.
    pub async fn solve(
        &self,
        player_id: &str,
        player_code: Option<&str>,
        kind: ChallengeKind,
        challenges: &[String],
    ) -> Result<Answers, Error> {
        let mut answers = self
            .solve_batch(
                player_id,
                player_code.map(str::to_owned),
                vec![(kind, challenges.to_vec())],
            )
            .await?;
        answers
            .pop()
            .ok_or_else(|| Error::Internal("the solver gave no answer".into()))
    }

    #[cfg(test)]
    async fn eval(&self, code: &str) -> Result<String, Error> {
        let (reply, answer) = oneshot::channel();
        self.send(Job::Eval {
            code: code.to_owned(),
            reply,
        })?;
        answer.await.map_err(|_| solver_gone())?
    }

    fn send(&self, job: Job) -> Result<(), Error> {
        self.jobs.send(job).map_err(|_| solver_gone())
    }
}

fn solver_gone() -> Error {
    Error::Internal("the challenge solver stopped".into())
}

#[async_trait]
impl ChallengeSolver for Solver {
    fn has_player(&self, player_id: &str) -> bool {
        player_js::cache_path(&self.players_dir, player_id, player_js::PREPROCESSED_SUFFIX)
            .is_some_and(|p| p.is_file())
    }

    fn prepare(&self, player_id: &str, player_code: String) {
        if player_js::valid_player_id(player_id) {
            // A gone thread is reported by the solve that follows.
            let _ = self.send(Job::Prepare {
                player_id: player_id.to_owned(),
                player_code,
            });
        }
    }

    fn prime(&self, player_id: &str) {
        if player_js::valid_player_id(player_id) {
            // A gone thread is reported by the solve that follows.
            let _ = self.send(Job::Prime {
                player_id: player_id.to_owned(),
            });
        }
    }

    async fn solve_batch(
        &self,
        player_id: &str,
        player_code: Option<String>,
        requests: Vec<(ChallengeKind, Vec<String>)>,
    ) -> Result<Vec<Answers>, Error> {
        if !player_js::valid_player_id(player_id) {
            return Err(Error::Internal("not a player id".into()));
        }
        let (reply, answer) = oneshot::channel();
        self.send(Job::Solve {
            player_id: player_id.to_owned(),
            player_code,
            requests,
            reply,
        })?;
        answer.await.map_err(|_| solver_gone())?
    }
}

/// The solver thread's state.
struct Worker {
    lib: &'static str,
    core: &'static str,
    /// The process with the scripts, started on first use and again after a call fails (a failed
    /// call can leave half-built state behind, and a new one costs only the `lib` parse).
    scripts: Option<Scripts>,
    /// The player version `scripts` keeps.
    kept: Option<String>,
    players_dir: PathBuf,
    /// What to run the prep and the scripts in; `None` runs both in this process.
    program: Option<PathBuf>,
}

impl Worker {
    fn run(&mut self, job: Job) {
        match job {
            Job::Solve {
                player_id,
                player_code,
                requests,
                reply,
            } => {
                let result = self.solve(&player_id, player_code, &requests);
                if result.is_err() {
                    self.reset();
                }
                // The caller may have given up (dropped its future); nothing to do then.
                let _ = reply.send(result);
            }
            Job::Prepare {
                player_id,
                player_code,
            } => {
                if self.prepare(&player_id, &player_code).is_err() {
                    self.reset();
                }
            }
            Job::Prime { player_id } => {
                // Best effort: if this fails, the solve that follows loads it again and
                // reports the error.
                if self.load(&player_id).is_err() {
                    self.reset();
                }
            }
            #[cfg(test)]
            Job::Eval { code, reply } => {
                let result = self.scripts().and_then(|s| s.call(&Call::Eval, &code));
                let result = result.map(|(_, text)| text);
                if result.is_err() {
                    self.reset();
                }
                let _ = reply.send(result);
            }
        }
        // glibc keeps the pages of the player scripts that passed through here, megabytes each.
        #[cfg(target_env = "gnu")]
        // SAFETY: malloc_trim only returns free heap pages to the OS; no preconditions.
        unsafe {
            libc::malloc_trim(0);
        }
    }

    /// Ends the process after a failed call, so the next call starts from a clean `lib` + `core`.
    fn reset(&mut self) {
        self.scripts = None;
        self.kept = None;
    }

    /// The process, a new one when there is none or it has died (which it says itself).
    fn scripts(&mut self) -> Result<&mut Scripts, Error> {
        if self.scripts.as_mut().is_some_and(|s| s.ready().is_err()) {
            self.reset();
        }
        if self.scripts.is_none() {
            let started = match &self.program {
                Some(program) => Scripts::in_process(program),
                None => Scripts::on_thread(self.lib, self.core),
            };
            // Internal: ours, not the player's (see the trait).
            self.scripts = Some(started.map_err(|e| {
                Error::Internal(format!(
                    "could not start the challenge solver: {}",
                    e.kind()
                ))
            })?);
            crate::trace::mark("solver process started");
        }
        Ok(self.scripts.as_mut().expect("just set"))
    }

    fn solve(
        &mut self,
        player_id: &str,
        player_code: Option<String>,
        requests: &Requests,
    ) -> Result<Vec<Answers>, Error> {
        // Warm: the kept player (primed, or left by an earlier song), or the cached one.
        if self.load(player_id)? {
            return self.answer(requests);
        }
        // Cold: the whole player through `jsc`, which hands back the preprocessed player.
        // Internal, not StreamFailed, without the code: the caller's slip (or the cache
        // pruned since it asked `has_player`), which says nothing about this player (see the
        // trait).
        let Some(code) = player_code else {
            return Err(Error::Internal(
                "the player script is needed but was not given".into(),
            ));
        };
        // The Rust prep first (`prep`: about 3 s and 190 MB less than `jsc`'s), then the kept
        // player answers. If either step fails, `jsc` below is the reference and gets a go.
        match self.preprocess(&code) {
            Some(pre) => {
                crate::trace::mark("player preprocessed");
                match self
                    .keep(player_id, &pre)
                    .and_then(|()| self.answer(requests))
                {
                    Ok(answers) => {
                        self.store_preprocessed(player_id, &pre);
                        return Ok(answers);
                    }
                    Err(e) => {
                        eprintln!(
                            "ytmfast: the player prep's answer failed ({}); trying yt-dlp's",
                            e.code()
                        );
                        self.reset();
                    }
                }
            }
            None => eprintln!("ytmfast: the player prep did not know this player; trying yt-dlp's"),
        }
        let call = Call::Player(requests.clone());
        let (answers, pre) = self.scripts()?.call(&call, &code)?;
        if !pre.is_empty() {
            self.store_preprocessed(player_id, &pre);
        }
        Ok(answers)
    }

    /// `Job::Prepare`: the Rust prep, kept and cached only once it answers a probe challenge,
    /// so a prep that runs but can't solve never reaches the cache (where a song would meet
    /// it as a failing player instead of falling back to `jsc`).
    fn prepare(&mut self, player_id: &str, code: &str) -> Result<(), Error> {
        if self.load(player_id)? {
            return Ok(());
        }
        let Some(pre) = self.preprocess(code) else {
            return Ok(());
        };
        self.keep(player_id, &pre)?;
        self.answer(&vec![(ChallengeKind::N, vec![PROBE_N.into()])])?;
        self.store_preprocessed(player_id, &pre);
        Ok(())
    }

    fn preprocess(&self, code: &str) -> Option<String> {
        match &self.program {
            Some(program) => prep::preprocess_in_child(program, code),
            None => prep::preprocess(code),
        }
    }

    fn store_preprocessed(&self, player_id: &str, pre: &str) {
        // A failed write only costs the next call a cold solve; the answer is good.
        if let Err(e) = player_js::store_cached(
            &self.players_dir,
            player_id,
            player_js::PREPROCESSED_SUFFIX,
            pre,
        ) {
            eprintln!("ytmfast: could not cache the preprocessed player: {e}");
        }
    }

    /// Makes `player_id` the kept player. True when it is kept (already, or loaded now from
    /// the disk cache); false when it isn't cached, which leaves a cold solve.
    fn load(&mut self, player_id: &str) -> Result<bool, Error> {
        // Started before the disk is read, or the player prepared: the scripts load meanwhile.
        self.scripts()?;
        if self.kept.as_deref() == Some(player_id) {
            return Ok(true);
        }
        if self.kept.is_some() {
            // Another version is kept: a new process, so the old player's memory is given back as
            // a whole, not left as holes the new one grows around (measured: the resident size
            // crept up by 8 to 14 MB over the version switches of a day).
            self.reset();
            self.scripts()?;
        }
        let Some(pre) =
            player_js::load_cached(&self.players_dir, player_id, player_js::PREPROCESSED_SUFFIX)
        else {
            return Ok(false);
        };
        crate::trace::mark("preprocessed player from the cache");
        self.keep(player_id, &pre)?;
        Ok(true)
    }

    /// Runs a preprocessed player and keeps it for `answer`.
    fn keep(&mut self, player_id: &str, pre: &str) -> Result<(), Error> {
        self.scripts()?.call(&Call::Load, pre)?;
        self.kept = Some(player_id.to_owned());
        crate::trace::mark("preprocessed player kept");
        Ok(())
    }

    /// The kept player's answers. Never from `scripts()`: a new process would have no player, and
    /// fail as if the player were at fault.
    fn answer(&mut self, requests: &Requests) -> Result<Vec<Answers>, Error> {
        let scripts = self.scripts.as_mut().ok_or_else(solver_gone)?;
        scripts.ready()?;
        let (answers, _) = scripts.call(&Call::Answer(requests.clone()), "")?;
        crate::trace::mark("solver answered from the kept player");
        Ok(answers)
    }
}

/// A script's own words as one of our errors. Cut short, and dropped if they name a URL: no error
/// may carry one (ruling R6), and stack traces aren't for the user.
fn js_failed(msg: &str) -> Error {
    let msg: String = msg.lines().next().unwrap_or("").chars().take(200).collect();
    if msg.contains("://") || msg.is_empty() {
        return Error::StreamFailed("challenge solver failed".into());
    }
    Error::StreamFailed(format!("challenge solver: {msg}"))
}

#[cfg(test)]
mod tests {
    use super::js::{Js, SHIM_JS};
    use super::*;
    use std::time::{Duration, Instant};

    fn solver() -> (tempfile::TempDir, Solver) {
        let tmp = tempfile::tempdir().unwrap();
        let s = Solver::new(tmp.path().to_path_buf());
        (tmp, s)
    }

    #[tokio::test]
    async fn sandbox_has_no_io() {
        let (_tmp, s) = solver();
        let out = s
            .eval(
                "[typeof require, typeof fetch, typeof std, typeof os, typeof Deno, \
                  typeof process, typeof XMLHttpRequest, typeof import_meta].join(',')",
            )
            .await
            .unwrap();
        assert_eq!(out, ["undefined"; 8].join(","));
        // No module loader either: a dynamic import can't reach a file.
        let err = s.eval("import('/etc/passwd')").await;
        assert!(
            err.is_err() || !err.unwrap().contains("root"),
            "import must not load files"
        );
    }

    #[tokio::test]
    async fn memory_hog_is_cut() {
        let (_tmp, s) = solver();
        // 200 MiB of strings, kept alive in an array.
        let r = s
            .eval("const a = []; for (let i = 0; i < 200; i++) a.push('x'.repeat(1 << 20) + i); String(a.length)")
            .await;
        assert!(r.is_err(), "{r:?}");
        assert_eq!(s.eval("String(1 + 1)").await.unwrap(), "2");
    }

    /// A stand-in `jsc` that answers each challenge with what it was called with, so the test
    /// can check the request shape the real `core.min.js` gets.
    const ECHO_LIB: &str = "var lib = { lib: { marker: 'lib-loaded' } };";
    const ECHO_CORE: &str = r#"
        const marker = require("marker");
        var jsc = { default: function (d) {
            const code = d.type === "player" ? d.player : d.preprocessed_player;
            const out = {
                type: "result",
                responses: d.requests.map(r => ({
                    type: "result",
                    data: Object.fromEntries(r.challenges.map(c => [c,
                        [d.type, String(d.output_preprocessed), r.type, c, code, marker].join("|")]))
                })),
            };
            // A real (tiny) preprocessed player: `GLUE_JS` runs it, so it must set `_result`.
            // It counts its runs, so a test can tell a kept player from a reloaded one.
            if (d.type === "player" && d.output_preprocessed) out.preprocessed_player =
                `globalThis.runs = (globalThis.runs || 0) + 1;
                 _result.n = c => ["kept", "n", c, "${d.player}", runs].join("|");
                 _result.sig = c => ["kept", "sig", c, "${d.player}", runs].join("|");`;
            return out;
        } };
    "#;

    #[tokio::test]
    async fn jsc_protocol() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Solver::with_scripts(tmp.path().to_path_buf(), ECHO_LIB, ECHO_CORE);
        let id = "0000000a";
        assert!(!s.has_player(id));

        // Cold: the player code goes in, the preprocessed player comes back and is cached.
        let got = s
            .solve_batch(
                id,
                Some("CODE".into()),
                vec![
                    (ChallengeKind::N, vec!["n1".into(), "n2".into()]),
                    (ChallengeKind::Sig, vec!["s1".into()]),
                ],
            )
            .await
            .unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["n1"], "player|true|n|n1|CODE|lib-loaded");
        assert_eq!(got[0]["n2"], "player|true|n|n2|CODE|lib-loaded");
        assert_eq!(got[1]["s1"], "player|true|sig|s1|CODE|lib-loaded");
        assert!(s.has_player(id));
        let cached = tmp.path().join("players").join(format!("{id}.js"));
        assert!(
            std::fs::read_to_string(&cached)
                .unwrap()
                .contains("_result.n")
        );

        // Warm: no code needed; the cached preprocessed player is run once and kept.
        let got = s
            .solve(id, None, ChallengeKind::Sig, &["s2".to_string()])
            .await
            .unwrap();
        assert_eq!(got["s2"], "kept|sig|s2|CODE|1");
        // Kept: the next call doesn't run it again (still run 1), even with the file gone.
        std::fs::remove_file(&cached).unwrap();
        let got = s
            .solve(id, None, ChallengeKind::N, &["n3".to_string()])
            .await
            .unwrap();
        assert_eq!(got["n3"], "kept|n|n3|CODE|1");

        // Cold with no code is an error, not a guess. `internal`: the caller's slip (or the
        // cache pruned between `has_player` and the call), not a sign the scripts fail on
        // this player, so `Streams` doesn't mark the player as failed for it.
        let e = s
            .solve("0000000b", None, ChallengeKind::N, &[])
            .await
            .unwrap_err();
        assert_eq!(e.code(), "internal");
        // A malformed id never names a file.
        assert!(
            s.solve("../../etc", Some("x"), ChallengeKind::N, &[])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn prime_loads_the_cached_player_and_a_new_version_replaces_it() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Solver::with_scripts(tmp.path().to_path_buf(), ECHO_LIB, ECHO_CORE);
        for (id, code) in [("0000000a", "A"), ("0000000b", "B")] {
            s.solve(id, Some(code), ChallengeKind::N, &["c".into()])
                .await
                .unwrap();
        }
        // Not cached: does nothing, and the solve after it still needs the code.
        s.prime("0000000c");
        let e = s
            .solve("0000000c", None, ChallengeKind::N, &["c".into()])
            .await;
        assert_eq!(e.unwrap_err().code(), "internal");
        // Primed, then answered from the kept player: one run (the counter is global).
        s.prime("0000000a");
        let got = s
            .solve("0000000a", None, ChallengeKind::N, &["x".into()])
            .await
            .unwrap();
        assert_eq!(got["x"], "kept|n|x|A|1");
        // A different version replaces the kept one (in a fresh runtime, so the run counter
        // starts again at 1), and switching back runs it again.
        let got = s
            .solve("0000000b", None, ChallengeKind::N, &["x".into()])
            .await
            .unwrap();
        assert_eq!(got["x"], "kept|n|x|B|1");
        let got = s
            .solve("0000000a", None, ChallengeKind::N, &["x".into()])
            .await
            .unwrap();
        assert_eq!(got["x"], "kept|n|x|A|1");
        // The same version again is answered by the kept player (its run counter stays 1: the
        // counter counts loads), not by a new runtime.
        let got = s
            .solve("0000000a", None, ChallengeKind::N, &["y".into()])
            .await
            .unwrap();
        assert_eq!(got["y"], "kept|n|y|A|1");
    }

    #[tokio::test]
    async fn prepare_caches_only_a_player_that_answers() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Solver::with_scripts(tmp.path().to_path_buf(), ECHO_LIB, ECHO_CORE);
        // A tiny player in the two-statement shape whose URL builder reverses `n`.
        let good = r#"var p = {};
(function (g) {
    var window = this;
    g.U = function (b, sp, sig) { this.q = { s: sig }; };
    g.U.prototype.set = function (k, v) { this.q[k] = v; };
    g.U.prototype.get = function (k) { return this.q[k]; };
    g.U.prototype.go = function () { if (this.q.n) this.q.n = this.q.n.split("").reverse().join(""); };
    g.mk = function (a, b, c) { var u = new g.U(a, b, c); u.set("alr", "yes"); return u; };
})(p);"#;
        s.prepare("0000000a", good.into());
        let got = s
            .solve("0000000a", None, ChallengeKind::N, &["abc".into()])
            .await
            .unwrap();
        assert_eq!(got["abc"], "cba");
        assert!(s.has_player("0000000a"), "cached");
        // Its builder throws: it runs, but can't answer, so it is not cached.
        s.prepare(
            "0000000b",
            good.replace("u.set(\"alr\"", "throw 1; u.set(\"alr\""),
        );
        // Not a shape the prep knows: nothing happens.
        s.prepare("0000000c", "var x = 1;".into());
        // A solve waits behind the jobs above, so they are done by now.
        assert!(
            s.solve("0000000c", None, ChallengeKind::N, &[])
                .await
                .is_err()
        );
        assert!(!s.has_player("0000000b"));
        assert!(!s.has_player("0000000c"));
    }

    #[tokio::test]
    async fn kept_player_errors_become_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let players = tmp.path().join("players");
        std::fs::create_dir_all(&players).unwrap();
        // No sig function, and an n function that throws.
        std::fs::write(
            players.join("0000000a.js"),
            "_result.n = c => { throw new Error('boom ' + c); };",
        )
        .unwrap();
        // A player that doesn't even run.
        std::fs::write(players.join("0000000b.js"), "this is not javascript").unwrap();
        let s = Solver::with_scripts(tmp.path().to_path_buf(), ECHO_LIB, ECHO_CORE);
        let e = s
            .solve("0000000a", None, ChallengeKind::N, &["one".into()])
            .await
            .unwrap_err();
        assert!(e.to_string().contains("boom one"), "{e}");
        let e = s
            .solve("0000000a", None, ChallengeKind::Sig, &["s".into()])
            .await
            .unwrap_err();
        assert!(
            e.to_string().contains("Failed to extract sig function"),
            "{e}"
        );
        let e = s
            .solve("0000000b", None, ChallengeKind::N, &["c".into()])
            .await
            .unwrap_err();
        assert_eq!(e.code(), "stream_failed");
    }

    #[tokio::test]
    async fn jsc_errors_become_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let core = r#"var jsc = { default: function (d) {
            if (d.requests[0].challenges[0] === "top") return { type: "error", error: "whole call failed" };
            return { type: "result", responses: [{ type: "error", error: "Failed to extract n function" }] };
        } };"#;
        let s = Solver::with_scripts(tmp.path().to_path_buf(), ECHO_LIB, core);
        let e = s
            .solve("0000000a", Some("x"), ChallengeKind::N, &["top".into()])
            .await
            .unwrap_err();
        assert_eq!(e.code(), "stream_failed");
        let e = s
            .solve("0000000a", Some("x"), ChallengeKind::N, &["one".into()])
            .await
            .unwrap_err();
        assert!(
            e.to_string().contains("Failed to extract n function"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn preprocessed_cache_keeps_three() {
        let tmp = tempfile::tempdir().unwrap();
        let s = Solver::with_scripts(tmp.path().to_path_buf(), ECHO_LIB, ECHO_CORE);
        let players = tmp.path().join("players");
        let ids = ["0000000a", "0000000b", "0000000c", "0000000d"];
        for (i, id) in ids.iter().enumerate() {
            s.solve(id, Some("CODE"), ChallengeKind::N, &["c".into()])
                .await
                .unwrap();
            // Distinct mtimes, oldest first, whatever the file system's clock resolution.
            let f = std::fs::File::options()
                .write(true)
                .open(players.join(format!("{id}.js")))
                .unwrap();
            f.set_modified(std::time::SystemTime::now() - Duration::from_secs(100 - i as u64 * 10))
                .unwrap();
        }
        // Storing the fourth pruned the folder: the first (oldest mtime) went.
        assert!(
            !players.join("0000000a.js").exists(),
            "the oldest is removed"
        );
        for id in &ids[1..] {
            assert!(players.join(format!("{id}.js")).exists(), "{id} is kept");
        }
        assert!(!s.has_player("0000000a"));
    }

    /// The player shape ejs 0.9.0 learned: its strings sit in one table, so no function says
    /// `"alr", "yes"` and the `prep` finds no URL builder. The bundled scripts must answer it
    /// in QuickJS (0.8.0 threw "no solutions"), and that answer is cached for the warm calls.
    #[tokio::test]
    async fn a_player_with_a_string_table_is_solved_by_the_scripts() {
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
        let (_tmp, s) = solver();
        let requests = vec![
            (ChallengeKind::N, vec!["abc".to_string()]),
            (ChallengeKind::Sig, vec!["x/y=".to_string()]),
        ];
        for code in [Some(player.to_string()), None] {
            let got = s
                .solve_batch("0000000a", code, requests.clone())
                .await
                .unwrap();
            assert_eq!(got[0]["abc"], "cba");
            assert_eq!(got[1]["x/y="], "/y=");
        }
    }

    /// The real scripts on a real player give the same answers in QuickJS as in deno (the
    /// runtime yt-dlp prefers). The cold solve here goes through the Rust `prep`, so this is
    /// also the check that `prep` matches `jsc` (on 2026-10-13 it did on six players:
    /// 21090930, 22cb88bc, 5203c085, 7daa59ad, f2999a12 and the web app's ES6 22cb88bc;
    /// a "trying yt-dlp's" line in the output means it fell back and proved nothing). Needs `deno` and either `YTMFAST_TEST_PLAYER_JS` (a saved
    /// `base.js`, named `<player id>.base.js`) or the network for an unauthenticated download
    /// of the current player. Prints the cold and warm solve times, and the scripts' own.
    /// Run: `cargo test --release --lib quickjs_matches_deno -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs deno and a real player script"]
    async fn quickjs_matches_deno() {
        let (id, code) = match std::env::var_os("YTMFAST_TEST_PLAYER_JS") {
            Some(path) => {
                let path = std::path::PathBuf::from(path);
                let name = path.file_name().unwrap().to_str().unwrap().to_owned();
                let id = name.split('.').next().unwrap().to_owned();
                (id, std::fs::read_to_string(&path).unwrap())
            }
            None => {
                let http = crate::net::client("ytmfast-test/0");
                let id = player_js::current_player_id(&http).await.unwrap();
                let base = url::Url::parse(player_js::WEB_BASE).unwrap();
                let code = player_js::fetch_player(&http, &base, &id).await.unwrap();
                (id, code)
            }
        };
        let n: Vec<String> = ["ZdZIqFPQK-Ty8wId", "abcdefghijklmnop", "0123456789_-ABCD"]
            .map(String::from)
            .to_vec();
        let sig: Vec<String> = vec![
            "gN7a-hudCuAuPH6fByOk1_GNXN0yNMHShjZXS2VOgsEItAJz0tipeavEOmNdYN-wUtcEqD3bCXjc0iyKfAyZxCBGgIARwsSdQfJ2CJtt".into(),
            "AOq0QJ8wRAIgXmPlOPSBkkUs1bYFYlJCfe29xx8j7v1pDL0QwbdV96sCIEzpWqMGkFR20CFOg51Tp-7vj_EMu-m37KtXJ2OySqa0q".into(),
        ];
        let requests = vec![
            (ChallengeKind::N, n.clone()),
            (ChallengeKind::Sig, sig.clone()),
        ];

        let tmp = tempfile::tempdir().unwrap();
        let s = Solver::new(tmp.path().to_path_buf());
        let start = Instant::now();
        let cold = s
            .solve_batch(&id, Some(code.clone()), requests.clone())
            .await
            .unwrap();
        let cold_ms = start.elapsed().as_millis();
        // The GC and trim run after the reply; give them a moment.
        tokio::time::sleep(Duration::from_millis(300)).await;
        eprintln!("RSS after the cold solve: {} MiB", rss_mib());
        let mut warm_ms = Vec::new();
        for _ in 0..5 {
            // Calls are seconds apart in use; this keeps the clean-up after each one (GC,
            // trim) out of the next one's time.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let start = Instant::now();
            let warm = s.solve_batch(&id, None, requests.clone()).await.unwrap();
            warm_ms.push(start.elapsed().as_millis());
            assert_eq!(warm, cold);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        eprintln!("RSS after the warm solves: {} MiB", rss_mib());
        // A new solver (a restarted engine) with the preprocessed player on disk.
        drop(s);
        let s = Solver::new(tmp.path().to_path_buf());
        let start = Instant::now();
        let restarted = s.solve_batch(&id, None, requests.clone()).await.unwrap();
        let restart_ms = start.elapsed().as_millis();
        assert_eq!(restarted, cold);
        eprintln!(
            "player {id}: cold {cold_ms} ms, warm {warm_ms:?} ms, \
             first call after restart (warm disk cache) {restart_ms} ms"
        );

        // The scripts alone, without the prep: what a player the prep doesn't know costs.
        let (player, asked) = (code.clone(), requests.clone());
        let (by_scripts, scripts_ms) = std::thread::Builder::new()
            .stack_size(THREAD_STACK)
            .spawn(move || {
                let js = Js::new(LIB_JS, CORE_JS).unwrap();
                let start = Instant::now();
                let out = js.run(&Call::Player(asked), &player);
                let took = start.elapsed().as_millis();
                (out.unwrap().0, took)
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(by_scripts, cold);
        eprintln!("player {id}: the scripts alone {scripts_ms} ms");

        // The same call in deno, the way yt-dlp makes it.
        let data = serde_json::json!({
            "type": "player",
            "player": code,
            "requests": [
                {"type": "n", "challenges": n},
                {"type": "sig", "challenges": sig},
            ],
            "output_preprocessed": false,
        });
        let script = format!(
            "{LIB_JS}\n{SHIM_JS}\n{CORE_JS}\nconsole.log(JSON.stringify(jsc.default({data})));\n"
        );
        let mut child = std::process::Command::new("deno")
            .args([
                "run",
                "--ext=js",
                "--no-code-cache",
                "--no-prompt",
                "--no-remote",
                "--no-lock",
                "--node-modules-dir=none",
                "--no-config",
                "--no-npm",
                "--cached-only",
                "-",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("deno is installed");
        {
            use std::io::Write;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let out: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let deno: Vec<Answers> = out["responses"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                assert_eq!(r["type"], "result", "{r}");
                serde_json::from_value(r["data"].clone()).unwrap()
            })
            .collect();
        assert_eq!(cold, deno);
        // Real answers, not echoes.
        for c in &n {
            assert_ne!(&cold[0][c], c);
        }
    }

    fn rss_mib() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
        let kib: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        kib / 1024
    }
}
