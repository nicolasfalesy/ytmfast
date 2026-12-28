//! The process that runs YouTube's player script, and the pipe to it.
//!
//! Why a process: the script is YouTube's, whatever it holds, and no limit inside our own process
//! can stop every script. QuickJS asks an interrupt handler whether to go on, but its Promise code
//! catches the resulting error, and some of its loops never ask (`[].reverse.call({length: 2 **
//! 53 - 1})`). With a full heap it can abort (2026-12-27, tried). So the time limit is a kernel
//! timer in a process that holds nothing else: when it runs out the process ends, whatever the
//! script was doing, and `Scripts::call` says so. A crash in QuickJS ends there too, and not the music.
//!
//! The process is kept between songs, with the player loaded, and waits in `read`. The scripts to
//! run come through its stdin, and the kernel lets it open no file (`lockdown`).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::js::{Js, THREAD_STACK};
use super::lockdown::lock_down;
use super::{Answers, CORE_JS, LIB_JS, Requests, js_failed, player_js};
use crate::error::Error;

/// The hidden command that is the process (`main.rs`): calls on stdin, replies on stdout.
pub const CHILD_COMMAND: &str = "solve-player";

/// One call to the scripts, on the player that travels with it.
#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Call {
    /// Runs a preprocessed player once and keeps its two functions for `Answer`.
    Load,
    Answer(Requests),
    /// The whole player through the scripts' own entry point, which hands back the preprocessed
    /// player with the answers.
    Player(Requests),
    /// Any code, for the sandbox tests.
    #[cfg(test)]
    Eval,
}

/// The spec's limit for one call.
const CALL_LIMIT: Duration = Duration::from_secs(5);
/// A wider one for `Call::Player`, once per player version at most. Measured on player 8ab5c328
/// (2026-10-04, release build): 3.2 s on a performance core, 5.0 s on an efficiency core and 5.5 s
/// on a low-power core. With 5 s no player would ever be cached there.
const PLAYER_LIMIT: Duration = Duration::from_secs(15);

impl Call {
    fn limit(&self) -> Duration {
        match self {
            Call::Player(_) => PLAYER_LIMIT,
            _ => CALL_LIMIT,
        }
    }

    /// Whether `answers` has one for every challenge.
    fn answered_by(&self, answers: &[Answers]) -> bool {
        let (Call::Answer(requests) | Call::Player(requests)) = self else {
            return true;
        };
        answers.len() == requests.len()
            && requests
                .iter()
                .zip(answers)
                .all(|((_, asked), got)| asked.iter().all(|c| got.contains_key(c)))
    }
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Answers(Vec<Answers>),
    /// What the scripts threw, in their own words.
    Failed(String),
}

/// The longest message line and text either side takes in. A player is at most
/// `MAX_PLAYER_SCRIPT`, and preparing it adds a little.
const MAX_LINE: u64 = 1 << 20;
const MAX_TEXT: usize = 2 * player_js::MAX_PLAYER_SCRIPT;

/// Writes `message` with `text`: a JSON line that ends with the text's length, then the text as it
/// is. The text is megabytes of script, which JSON would escape on one side and parse on the other.
/// Nothing is written, and the error is `InvalidData`, when `receive` would refuse it.
fn send(to: &mut impl Write, message: &impl Serialize, text: &str) -> io::Result<()> {
    let mut line = serde_json::to_vec(&(message, text.len()))?;
    line.push(b'\n');
    if line.len() as u64 > MAX_LINE || text.len() > MAX_TEXT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    to.write_all(&line)?;
    to.write_all(text.as_bytes())?;
    to.flush()
}

/// Reads what `send` wrote. An error when the pipe closed, or on anything else than a message.
fn receive<T: DeserializeOwned>(from: &mut impl BufRead) -> io::Result<(T, String)> {
    let mut line = Vec::new();
    from.by_ref().take(MAX_LINE).read_until(b'\n', &mut line)?;
    let (message, len): (T, usize) = serde_json::from_slice(&line)?;
    if len > MAX_TEXT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut text = vec![0; len];
    from.read_exact(&mut text)?;
    let text = String::from_utf8(text).map_err(|_| io::ErrorKind::InvalidData)?;
    Ok((message, text))
}

/// The engine's end: one process with the scripts loaded, or a thread of this one in tests.
pub(super) struct Scripts {
    to: Box<dyn Write>,
    from: Box<dyn BufRead>,
    process: Option<Child>,
    /// The last reply was read, and the empty line that says the clean-up after it is done was not.
    cleaning_up: bool,
}

impl Scripts {
    /// Starts `program`, which is this same binary. The scripts load while the caller goes on.
    pub(super) fn in_process(program: &Path) -> io::Result<Scripts> {
        // The one setting it has a use for: the time zone of a script's dates. Named even when it is
        // the default, or glibc could look for its file again, which `lockdown` refuses.
        let zone = std::env::var_os("TZ").unwrap_or_else(|| ":/etc/localtime".into());
        let mut process = Command::new(program)
            .arg(CHILD_COMMAND)
            // A script that got out of QuickJS could read the rest (the user's name, their folders)
            // and send it out as an answer, which goes into a link to YouTube.
            .env_clear()
            .env("TZ", zone)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let calls = process.stdin.take().expect("piped above");
        // Room for a player in 3 or 4 writes instead of 50, each of which wakes the other side:
        // 3.5 ms of a first song's 189 (2026-12-27, medians of 5). Without it, just slower.
        // SAFETY: sets the size of a pipe that is open.
        unsafe { libc::fcntl(calls.as_raw_fd(), libc::F_SETPIPE_SZ, 1 << 20) };
        Ok(Scripts {
            to: Box::new(calls),
            from: Box::new(BufReader::new(process.stdout.take().expect("piped above"))),
            process: Some(process),
            cleaning_up: false,
        })
    }

    /// The same on a thread of this process, with no time limit and no filter.
    pub(super) fn on_thread(lib: &'static str, core: &'static str) -> io::Result<Scripts> {
        let (calls, to) = io::pipe()?;
        let (from, replies) = io::pipe()?;
        std::thread::Builder::new()
            .stack_size(THREAD_STACK)
            .spawn(move || serve(lib, core, BufReader::new(calls), replies, |_| ()))?;
        Ok(Scripts {
            to: Box::new(to),
            from: Box::new(BufReader::new(from)),
            process: None,
            cleaning_up: false,
        })
    }

    /// Waits until it can take a call. The error, and the end of its use, when it has died since the
    /// last one: in the clean-up after it, or from outside while it waited (out of memory, say).
    pub(super) fn ready(&mut self) -> Result<(), Error> {
        let cleaned_up =
            !std::mem::take(&mut self.cleaning_up) || self.from.read_exact(&mut [0]).is_ok();
        let runs = |p: &mut Child| matches!(p.try_wait(), Ok(None));
        if cleaned_up && self.process.as_mut().is_none_or(runs) {
            return Ok(());
        }
        Err(self.ended(CALL_LIMIT))
    }

    /// One call. After an error it can't be used again.
    pub(super) fn call(
        &mut self,
        call: &Call,
        text: &str,
    ) -> Result<(Vec<Answers>, String), Error> {
        match send(&mut self.to, call, text).and_then(|()| receive(&mut self.from)) {
            // Checked, not trusted: the script had this process to itself.
            Ok((Reply::Answers(answers), text)) if call.answered_by(&answers) => {
                self.cleaning_up = true;
                Ok((answers, text))
            }
            Ok((Reply::Failed(message), _)) => Err(js_failed(&message)),
            _ => Err(self.ended(call.limit())),
        }
    }

    /// Why there was no reply. `StreamFailed` when the script did it, which is remembered for the
    /// player version; `Internal` when it says nothing about the player.
    fn ended(&mut self, limit: Duration) -> Error {
        let status = self.process.as_mut().and_then(|process| {
            // It closed the pipe or sent something else than a reply. If it is still running, it
            // must not be waited for.
            let _ = process.kill();
            process.wait().ok()
        });
        if let Some(status) = status {
            eprintln!("ytmfast: the challenge solver ended early ({status})");
        }
        match status.and_then(|s| s.signal()) {
            Some(libc::SIGALRM) => Error::StreamFailed(format!(
                "the challenge solver took over {} s",
                limit.as_secs()
            )),
            // SIGSYS: the filter's, for 32-bit code (`lockdown`).
            Some(
                libc::SIGABRT
                | libc::SIGSEGV
                | libc::SIGBUS
                | libc::SIGILL
                | libc::SIGFPE
                | libc::SIGSYS,
            ) => Error::StreamFailed("the challenge solver crashed".into()),
            _ => Error::Internal("the challenge solver stopped".into()),
        }
    }
}

impl Drop for Scripts {
    fn drop(&mut self) {
        if let Some(process) = &mut self.process {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

/// The process itself.
pub fn child_main() -> ExitCode {
    // SAFETY: each sets one thing of this process; the name is a C string.
    unsafe {
        // A script may well end it: no core dump (it would hold the whole player, and raise the
        // desktop's crash notice).
        libc::prctl(libc::PR_SET_DUMPABLE, 0);
        // It is started as /proc/self/exe, and would show up as "exe".
        libc::prctl(libc::PR_SET_NAME, c"ytmfast-solver".as_ptr());
        // The time limit is this signal's own default, which ends the process.
        libc::signal(libc::SIGALRM, libc::SIG_DFL);
        // A blocked signal does nothing, and whoever started the engine may have blocked it.
        let mut alarm: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut alarm);
        libc::sigaddset(&mut alarm, libc::SIGALRM);
        libc::sigprocmask(libc::SIG_UNBLOCK, &alarm, std::ptr::null_mut());
        // One thread does all the work here, so glibc's second heap for it is only holes: 1.3 MB
        // of 29.8 with a player loaded (2026-12-27).
        #[cfg(target_env = "gnu")]
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
    let served = std::thread::Builder::new()
        .stack_size(THREAD_STACK)
        .spawn(|| {
            if let Err(e) = lock_down() {
                eprintln!("ytmfast: the solver's process could not be locked down: {e}");
                return false;
            }
            serve(
                LIB_JS,
                CORE_JS,
                io::stdin().lock(),
                io::stdout().lock(),
                |limit| {
                    // SAFETY: sets this process's one alarm; 0 takes it back.
                    unsafe { libc::alarm(limit.as_secs() as libc::c_uint) };
                },
            )
        })
        .map(|t| t.join());
    match served {
        Ok(Ok(true)) => ExitCode::SUCCESS,
        // No thread, no filter, scripts that don't load, or a panic (which has printed its own
        // message).
        _ => ExitCode::FAILURE,
    }
}

/// Answers calls until the pipe closes. `limit` is told how long the next step may take, and zero
/// when it is over. False when the scripts didn't load.
fn serve(
    lib: &str,
    core: &str,
    mut from: impl BufRead,
    mut to: impl Write,
    limit: impl Fn(Duration),
) -> bool {
    limit(CALL_LIMIT);
    let js = match Js::new(lib, core) {
        Ok(js) => js,
        Err(e) => {
            eprintln!("ytmfast: the solver's scripts did not load: {e}");
            return false;
        }
    };
    limit(Duration::ZERO);
    while let Ok((call, text)) = receive::<Call>(&mut from) {
        limit(call.limit());
        let sent = match js.run(&call, &text) {
            Ok((answers, text)) => send(&mut to, &Reply::Answers(answers), &text),
            Err(message) => send(&mut to, &Reply::Failed(message), ""),
        };
        let sent = match sent {
            // No real answer is this long. Said as the script's fault, which it is.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                send(&mut to, &Reply::Failed("its answer is too long".into()), "")
            }
            sent => sent,
        };
        drop(text);
        // After the reply, so the engine doesn't wait for it: each call leaves megabytes of
        // player text and bytecode behind, and QuickJS frees cycles only in a GC pass.
        limit(CALL_LIMIT);
        // Not right after loading: a player's answers don't wait for what it left for later.
        if !matches!(call, Call::Load) {
            js.finish_jobs();
        }
        js.rt.run_gc();
        // QuickJS frees into malloc, and glibc keeps freed pages in the process: without this
        // a cold solve (about 190 MiB at its peak) leaves it at that size for good.
        #[cfg(target_env = "gnu")]
        // SAFETY: malloc_trim only returns free heap pages to the OS; no preconditions.
        unsafe {
            libc::malloc_trim(0);
        }
        limit(Duration::ZERO);
        if sent
            .and_then(|()| to.write_all(b"\n"))
            .and_then(|()| to.flush())
            .is_err()
        {
            break;
        }
    }
    true
}
