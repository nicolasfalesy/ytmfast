//! The `ytmfast` command line.
//!
//! Hand-rolled parsing: four subcommands don't justify a CLI-parser dependency.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use ytmfast::audio::decode::loudness_gain;
use ytmfast::audio::fetch::{Relink, TrackBuffer};
use ytmfast::audio::player::{AudioEvent, AudioPlayer};
use ytmfast::audio::pw::PipeWireSink;
use ytmfast::audio::sink::{NullSink, Sink};
use ytmfast::auth::{
    KeyringStore, MemoryStore, SafeStorageKeys, Session, SessionStore, chromium, sidhash,
};
use ytmfast::control::{self, Exit, stop};
use ytmfast::engine::Engine;
use ytmfast::error::Error;
use ytmfast::innertube::{self, Account, Innertube, Renew, clients};
use ytmfast::paths;
use ytmfast::report::Reporter;
use ytmfast::solver::{Solver, child, prep};
use ytmfast::state;
use ytmfast::streams::lazy::{self, LazySession};
use ytmfast::streams::ytdlp::{self, YtDlpCommand};
use ytmfast::streams::{PLAYER_REFRESH_EVERY, Resolver, Streams, TrackMeta};

const USAGE: &str = "\
usage: ytmfast <command>

commands:
  daemon [--stay] [--null-sink]
                    run the engine and its control socket (systemd starts it through
                    ytmfast.socket); it quits after a few idle minutes, unless --stay
                    keeps it running until stopped; --null-sink plays into nothing
                    (benchmarks)
  import-session [--browser brave-origin] [--profile PATH]
                    store a YouTube Music session in the login keyring, read from the
                    pear-desktop profile (default: ~/.config/YouTube Music), or with
                    --browser brave-origin from the Brave Origin profile (default:
                    ~/.config/BraveSoftware/Brave-Origin/Default), opening its cookies
                    with the keyring's \"Brave Safe Storage\" key; it checks the
                    session with YouTube Music and prints the account's name first
  play <videoId> [--null-sink] [--seconds N]
                    play one song to the default output and exit (debug helper);
                    --null-sink plays in real time into nothing (benchmarks),
                    --seconds stops after N seconds

options:
  -h, --help        show this help
  -V, --version     show the version";

#[derive(Debug, PartialEq)]
enum Command {
    /// `null_sink`: play into a real-time `NullSink` instead of PipeWire.
    /// `stay`: never quit when idle (`--stay`).
    Daemon {
        null_sink: bool,
        stay: bool,
    },
    /// Where the session comes from, and the profile folder when `--profile` gave one.
    ImportSession {
        source: Source,
        profile: Option<PathBuf>,
    },
    Play(PlayArgs),
    /// The solver's own children (`prep::preprocess_in_child`, `solver::child`): not in the usage
    /// text.
    PrepPlayer,
    SolvePlayer,
    Version,
    Help,
    /// Anything we don't understand: print usage and exit 2.
    Usage,
}

/// The profile `import-session` reads.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Source {
    /// The `pear-desktop` app's (the default, as before `--browser` existed).
    PearDesktop,
    /// The Brave Origin browser's (`--browser brave-origin`).
    BraveOrigin,
}

#[derive(Debug, PartialEq)]
struct PlayArgs {
    video_id: String,
    /// Play into a `NullSink` paced in real time instead of PipeWire.
    null_sink: bool,
    /// Stop after this long.
    seconds: Option<f64>,
}

fn parse(args: impl IntoIterator<Item = String>) -> Command {
    let args: Vec<String> = args.into_iter().collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["daemon", rest @ ..] => parse_daemon(rest).unwrap_or(Command::Usage),
        ["import-session", rest @ ..] => parse_import(rest).unwrap_or(Command::Usage),
        ["play", rest @ ..] => parse_play(rest).map_or(Command::Usage, Command::Play),
        [prep::CHILD_COMMAND] => Command::PrepPlayer,
        [child::CHILD_COMMAND] => Command::SolvePlayer,
        ["-V" | "--version"] => Command::Version,
        ["-h" | "--help"] => Command::Help,
        _ => Command::Usage,
    }
}

/// `daemon`'s options, in any order, each at most once.
fn parse_daemon(args: &[&str]) -> Option<Command> {
    let (mut null_sink, mut stay) = (false, false);
    for a in args {
        match *a {
            "--null-sink" if !null_sink => null_sink = true,
            "--stay" if !stay => stay = true,
            _ => return None,
        }
    }
    Some(Command::Daemon { null_sink, stay })
}

/// `import-session`'s options, in any order, each at most once.
fn parse_import(args: &[&str]) -> Option<Command> {
    let mut source = None;
    let mut profile = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match *arg {
            "--browser" if source.is_none() => match *it.next()? {
                // The one browser read so far; a name it doesn't know is a usage error, not
                // a silent fall back to pear-desktop.
                "brave-origin" => source = Some(Source::BraveOrigin),
                _ => return None,
            },
            "--profile" if profile.is_none() => profile = Some(PathBuf::from(*it.next()?)),
            _ => return None,
        }
    }
    Some(Command::ImportSession {
        source: source.unwrap_or(Source::PearDesktop),
        profile,
    })
}

/// `play`'s arguments, in any order: the id once, each option at most once.
fn parse_play(args: &[&str]) -> Option<PlayArgs> {
    let mut video_id = None;
    let mut null_sink = false;
    let mut seconds = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match *arg {
            "--null-sink" if !null_sink => null_sink = true,
            "--seconds" if seconds.is_none() => {
                let n: f64 = it.next()?.parse().ok()?;
                if !(n.is_finite() && n > 0.0) {
                    return None;
                }
                seconds = Some(n);
            }
            a if !a.starts_with('-') && video_id.is_none() => video_id = Some(a.to_string()),
            _ => return None,
        }
    }
    Some(PlayArgs {
        video_id: video_id?,
        null_sink,
        seconds,
    })
}

/// The `pear-desktop` profile: Electron keeps an app's data in
/// `$XDG_CONFIG_HOME/<app name>`, else `~/.config/<app name>`, and the app is named
/// "YouTube Music".
fn default_profile_in(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    Some(config_dir_in(env)?.join("YouTube Music"))
}

/// Brave Origin's first profile: Chromium keeps its data in `$XDG_CONFIG_HOME/<vendor>/<app>`
/// (else `~/.config/…`), and Brave Origin's is `BraveSoftware/Brave-Origin`, its first
/// profile `Default`.
fn default_brave_origin_profile_in(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    Some(config_dir_in(env)?.join("BraveSoftware/Brave-Origin/Default"))
}

/// `$XDG_CONFIG_HOME` when it is absolute (a relative one is invalid by the spec), else
/// `~/.config`.
fn config_dir_in(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// Imports the session from the profile, checks it with YouTube Music and prints the
/// account's name, saves it in the login keyring, then stops a running engine so it can't
/// write its old session back over the new one. Prints the name and the cookie count: never a
/// value.
fn import_session(source: Source, profile: Option<PathBuf>) -> ExitCode {
    let env = |k: &str| std::env::var_os(k);
    let default = match source {
        Source::PearDesktop => default_profile_in(&env),
        Source::BraveOrigin => default_brave_origin_profile_in(&env),
    };
    let Some(profile) = profile.or(default) else {
        eprintln!("ytmfast: no home folder; pass --profile PATH");
        return ExitCode::from(1);
    };
    let not_signed_in = match source {
        Source::PearDesktop => NOT_SIGNED_IN,
        Source::BraveOrigin => BRAVE_NOT_SIGNED_IN,
    };
    // Runs before the async runtime below is built: the keyring lookup makes its own (a
    // runtime can't be started inside another).
    let imported = match source {
        Source::PearDesktop => chromium::import(&profile),
        Source::BraveOrigin => chromium::import_brave_origin(&profile, &SafeStorageKeys::brave()),
    };
    let session = match imported {
        Ok(s) => s,
        Err(Error::SignedOut) => {
            eprintln!("ytmfast: {not_signed_in}");
            return ExitCode::from(1);
        }
        Err(e) => {
            eprintln!("ytmfast: {e}");
            return ExitCode::from(1);
        }
    };
    // Checked before saving: a profile with YouTube cookies but no sign-in (a visitor's
    // cookies only) would replace a working session with one that can't sign a request.
    if !has_sign_in(&session) {
        eprintln!("ytmfast: {not_signed_in}");
        return ExitCode::from(1);
    }
    // One small runtime for the account check and the keyring calls; the daemon builds its own.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(_) => {
            eprintln!("ytmfast: could not start the async runtime");
            return ExitCode::from(1);
        }
    };
    // Spec A2 (ruling P19): the session must sign someone in before it replaces the saved
    // one, and the account's name shows which Google account it is (a browser signed in to
    // another one would otherwise swap the library silently). Any failure saves nothing: a
    // session that can't be checked is not known to work.
    let session = match runtime.block_on(check_account(session)) {
        Ok((mut session, account)) => {
            // The bar widget reads this line as it is ("Signed in as <name>").
            println!("Signed in as {}", account.name);
            // Kept with the session: the engine renews it on its own only for this account.
            session.account = account.channel_id;
            session
        }
        Err(Error::SignedOut) => {
            eprintln!("ytmfast: {not_signed_in}");
            return ExitCode::from(1);
        }
        Err(_) => {
            eprintln!("ytmfast: {CHECK_FAILED}");
            return ExitCode::from(1);
        }
    };
    let store = KeyringStore::new();
    if let Err(e) = runtime.block_on(store.save(&session)) {
        eprintln!("ytmfast: {e}");
        return ExitCode::from(1);
    }
    println!("Imported {} cookies", session.cookies.len());
    // Stopped after the save, so a failed save never stops the music for nothing.
    match stop_running_engine() {
        EngineStop::NoneRunning => {
            println!("No engine was running");
            ExitCode::SUCCESS
        }
        EngineStop::Stopped => {
            // Saved again: a cookie rotation the old engine saved while it stopped could
            // otherwise be the last word in the keyring.
            if let Err(e) = runtime.block_on(store.save(&session)) {
                eprintln!("ytmfast: {e}");
                return ExitCode::from(1);
            }
            println!("{ENGINE_STOPPED}");
            ExitCode::SUCCESS
        }
        EngineStop::Unreachable => {
            eprintln!(
                "ytmfast: an engine is running but did not stop; stop it (systemctl --user stop ytmfast.service) and import again"
            );
            ExitCode::from(1)
        }
    }
}

/// What `import-session` says after it stopped a running engine. It stops it, it does not
/// restart it: a socket-activated engine starts again on the next request, with the new
/// session (an engine started by hand does not start again).
const ENGINE_STOPPED: &str =
    "Stopped the running engine: the next play starts it again with the new session";

const NOT_SIGNED_IN: &str = "no YouTube sign-in in that profile; sign in to the app first";
/// The account check could not be made (no network, an error answer). The bar widget shows it
/// as it is.
const CHECK_FAILED: &str = "could not check the sign-in with YouTube Music; try again";

/// Asks YouTube Music who the session signs in (`Innertube::account`). Returns the session as
/// it is after the answer (a cookie the answer rotated is kept, so the copy saved is the
/// newest) and the account.
///
/// The check's own client saves rotations to a throwaway store: the keyring is written once,
/// by the caller, and only after the check passed. It never renews (`Renew`): it is the check
/// a renewal itself makes.
async fn check_account(session: Session) -> Result<(Session, Account), Error> {
    let shared = Arc::new(Mutex::new(session));
    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let account = account_api(shared.clone(), store).account().await?;
    let session = shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Ok((session, account))
}

/// Renews a session YouTube dropped from the Brave Origin profile, as `import-session
/// --browser brave-origin` would, but only for the same account (the user's picks,
/// 2026-10-07: on its own, same account only, a log line and no notice). Another account in the browser,
/// or a session with no account kept, is refused: the bar then shows Sign in again, and the
/// person decides.
struct BraveRenew {
    profile: PathBuf,
    /// The cookie file's size and change time at the last `stamp`, with the stamp read then:
    /// Brave rewrites the file every half minute or so while browsing, but the size and time
    /// alone show when it didn't, and that check costs one `stat`.
    last_look: Mutex<Option<(u64, std::time::SystemTime, Option<i64>)>>,
    /// The last read failed, and the log says so.
    read_failed: Mutex<bool>,
}

impl BraveRenew {
    fn new(profile: PathBuf) -> Self {
        BraveRenew {
            profile,
            last_look: Mutex::new(None),
            read_failed: Mutex::new(false),
        }
    }

    /// The log line for a read of the sign-in stamp, if it is news: the first failure after a
    /// read that worked. Why: while it fails the engine does not follow Brave's sign-in, and
    /// the only other sign of that is YouTube signing it out.
    fn news(&self, read: &Result<Option<i64>, Error>) -> Option<String> {
        let failed = read.is_err();
        let before = std::mem::replace(
            &mut *self.read_failed.lock().unwrap_or_else(|e| e.into_inner()),
            failed,
        );
        match read {
            // The errors are fixed texts (no cookie, no path).
            Err(e) if !before => Some(format!(
                "ytmfast: can't follow Brave's sign-in for now ({e})"
            )),
            _ => None,
        }
    }
}

#[async_trait::async_trait]
impl Renew for BraveRenew {
    async fn renew(&self, current: &Session) -> Result<Session, String> {
        let Some(want) = current.account.clone() else {
            return Err("the session has no account kept; import it once by hand".into());
        };
        // The stamp and the cookies come from ONE read of the cookie file (it was read three
        // times per take before), so a rotation between the two can't be missed either.
        // On a thread of its own, not `spawn_blocking`: the cookie key lookup starts a
        // runtime of its own, which can't be done on a thread inside this one.
        let profile = self.profile.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = tx.send(chromium::import_brave_origin_with_stamp(
                &profile,
                &SafeStorageKeys::brave(),
            ));
        });
        let (imported, stamp) = match rx.await {
            Ok(Ok(read)) => read,
            Ok(Err(Error::SignedOut)) => return Err(BRAVE_NOT_SIGNED_IN.into()),
            // The import's errors are fixed texts (no cookie, no path).
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => return Err("the Brave Origin import stopped".into()),
        };
        if !has_sign_in(&imported) {
            return Err(BRAVE_NOT_SIGNED_IN.into());
        }
        let (session, account) = check_account(imported).await.map_err(|e| match e {
            Error::SignedOut => BRAVE_NOT_SIGNED_IN.to_string(),
            _ => CHECK_FAILED.to_string(),
        })?;
        let mut session = same_account(session, &account, &want)?;
        session.browser_stamp = stamp;
        Ok(session)
    }

    fn stamp(&self) -> Option<i64> {
        let db = chromium::find_database(&self.profile)?;
        let meta = std::fs::metadata(&db).ok()?;
        let key = (meta.len(), meta.modified().ok()?);
        let mut last = self.last_look.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((len, time, stamp)) = *last
            && (len, time) == key
        {
            return stamp;
        }
        let read = chromium::brave_sign_in_stamp(&self.profile);
        if let Some(line) = self.news(&read) {
            eprintln!("{line}");
        }
        let stamp = read.ok().flatten();
        *last = Some((key.0, key.1, stamp));
        stamp
    }

    fn cached_stamp(&self) -> Option<Option<i64>> {
        let db = chromium::find_database(&self.profile)?;
        let meta = std::fs::metadata(&db).ok()?;
        let key = (meta.len(), meta.modified().ok()?);
        let last = self.last_look.lock().unwrap_or_else(|e| e.into_inner());
        match *last {
            Some((len, time, stamp)) if (len, time) == key => Some(stamp),
            _ => None,
        }
    }
}

/// `session` (whose account check found `account`) when that is the account `want`, with the
/// account kept; refused otherwise. A check that found no channel can't be matched, so it is
/// refused too.
fn same_account(mut session: Session, account: &Account, want: &str) -> Result<Session, String> {
    if account.channel_id.as_deref() != Some(want) {
        return Err("Brave Origin is signed in to another account".into());
    }
    session.account = Some(want.to_owned());
    Ok(session)
}

/// The client the account check goes through: production's (https, the allowlist). A debug
/// build alone also reads `YTMFAST_TEST_API_BASE`, the import tests' local fake server, so no
/// test reaches YouTube; a release build never looks at it, so nothing can send a real
/// session's check anywhere else.
fn account_api(session: Arc<Mutex<Session>>, store: Arc<dyn SessionStore>) -> Innertube {
    #[cfg(debug_assertions)]
    if let Some(base) = std::env::var("YTMFAST_TEST_API_BASE")
        .ok()
        .and_then(|b| url::Url::parse(&b).ok())
    {
        return Innertube::new(session, store, base);
    }
    Innertube::production(session, store)
}
/// The bar widget shows it as it is.
const BRAVE_NOT_SIGNED_IN: &str = "Brave Origin isn't signed in to YouTube Music";

/// True when the session can sign API requests: it holds a SAPISID cookie for the origin the
/// `player` request is signed for. Without one every request would be `signed_out`.
fn has_sign_in(session: &Session) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    sidhash::has_sid(session, clients::TV.origin, now)
}

/// What `import-session` did about a running engine.
#[derive(Debug, PartialEq)]
enum EngineStop {
    NoneRunning,
    Stopped,
    /// One is running but didn't answer `quit` or didn't exit in time.
    Unreachable,
}

/// Asks the user's running engine, if any, to quit, and waits for it to exit (`STOP_WAIT`
/// each for the reply and the exit). Never starts
/// one: the socket is only tried when an engine process exists (see `control::stop`).
fn stop_running_engine() -> EngineStop {
    let proc_root = std::path::Path::new("/proc");
    // SAFETY: getuid has no preconditions and can't fail.
    let uid = unsafe { libc::getuid() };
    let pids = stop::daemon_pids(proc_root, uid, std::process::id());
    if pids.is_empty() {
        return EngineStop::NoneRunning;
    }
    let Ok(dir) = paths::runtime_dir() else {
        return EngineStop::Unreachable;
    };
    let socket = dir.join(control::SOCKET_NAME);
    if stop::ask_to_quit(&socket, stop::STOP_WAIT)
        && stop::wait_gone(proc_root, &pids, stop::STOP_WAIT)
    {
        EngineStop::Stopped
    } else {
        EngineStop::Unreachable
    }
}

/// Plays one song to the end (or for `--seconds`). Prints the song's title and artist, and
/// errors; never a link (they carry access tokens).
fn play(args: PlayArgs) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(_) => {
            eprintln!("ytmfast: could not start the async runtime");
            return ExitCode::from(1);
        }
    };
    match runtime.block_on(play_track(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("ytmfast: {message}");
            ExitCode::from(1)
        }
    }
}

/// An `Error` for the terminal: its text and its code.
fn describe(e: Error) -> String {
    format!("{e} [{}]", e.code())
}

/// The real resolver and queue source over the session in the login keyring. The keyring is
/// read on the first resolve or queue request, not here (`LazySession`): the daemon answers
/// its socket and signals at once, a missing session is reported per play (usually
/// `signed_out`, as an error event the widget shows) instead of the daemon refusing to start,
/// and a session imported later is picked up. A message when a folder is missing.
fn backend() -> Result<Arc<LazySession>, String> {
    let store: Arc<dyn SessionStore> = Arc::new(KeyringStore::new());
    let cache = paths::cache_dir().map_err(|_| "no cache folder".to_string())?;
    let runtime_dir = paths::runtime_dir().map_err(|_| "no runtime folder".to_string())?;
    let api_store = store.clone();
    let brave_profile = default_brave_origin_profile_in(&|k: &str| std::env::var_os(k));
    let build: lazy::Build = Box::new(move |session| {
        let session = Arc::new(Mutex::new(session));
        let mut api = Innertube::production(session.clone(), api_store.clone());
        if let Some(profile) = brave_profile.clone() {
            api = api.with_renew(Arc::new(BraveRenew::new(profile)), innertube::RENEW_EVERY);
        }
        let api = Arc::new(api);
        let resolver = Arc::new(Streams::new(
            api.clone(),
            session,
            // This very program, even after an update has replaced its file.
            Arc::new(Solver::with_program(cache.clone(), "/proc/self/exe".into())),
            Arc::new(YtDlpCommand::new(runtime_dir.clone())),
            cache.clone(),
        ));
        // Between songs, keep the player version and the solver ready, so no song waits for
        // them. Sleeps first: the load that builds this is usually a song's, which looks the
        // version up itself.
        let refresh = resolver.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(PLAYER_REFRESH_EVERY).await;
                refresh.refresh_player().await;
            }
        });
        // Follows Brave's sign-in cookie rotations, so YouTube never signs out an old copy.
        let follow = api.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(innertube::FOLLOW_EVERY).await;
                follow.follow_browser().await;
            }
        });
        // One `Innertube` (so one session) for links, queues, play reports and browsing.
        lazy::Loaded {
            resolver: resolver.clone(),
            queue: api.clone(),
            reports: resolver,
            browser: api,
        }
    });
    Ok(Arc::new(LazySession::new(store, build)))
}

/// Runs the engine behind the control socket until `quit` or idle (never idle with `stay`).
fn daemon(null_sink: bool, stay: bool) -> ExitCode {
    // First, while this is the only thread: taking systemd's socket clears the LISTEN_*
    // variables, and changing the environment is only sound before other threads exist.
    // SAFETY: `main` calls this before anything has started a thread.
    let passed = match unsafe { control::take_systemd_listener() } {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ytmfast: {e}");
            return ExitCode::from(1);
        }
    };
    // Not started by systemd: bind the socket ourselves (refused if a daemon answers there).
    let (listener, bound) = match passed {
        Some(l) => (l, None),
        None => {
            let bound = paths::runtime_dir()
                .and_then(|dir| control::bind_socket(&dir.join(control::SOCKET_NAME)));
            match bound {
                Ok((l, b)) => (l, Some(b)),
                Err(e) => {
                    eprintln!("ytmfast: {e}");
                    return ExitCode::from(1);
                }
            }
        }
    };
    let code = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => match runtime.block_on(serve(listener, null_sink, stay)) {
            Ok(Exit::Idle) => {
                eprintln!("ytmfast: nothing played for a while; quitting");
                ExitCode::SUCCESS
            }
            Ok(Exit::Quit) => ExitCode::SUCCESS,
            Ok(Exit::Signal) => {
                eprintln!("ytmfast: stopping on a signal");
                ExitCode::SUCCESS
            }
            Ok(Exit::EngineGone) => {
                eprintln!("ytmfast: the engine stopped unexpectedly");
                ExitCode::from(1)
            }
            Err(message) => {
                eprintln!("ytmfast: {message}");
                ExitCode::from(1)
            }
        },
        Err(_) => {
            eprintln!("ytmfast: could not start the async runtime");
            ExitCode::from(1)
        }
    };
    if let Some(b) = bound {
        b.remove();
    }
    code
}

async fn serve(
    listener: std::os::unix::net::UnixListener,
    null_sink: bool,
    stay: bool,
) -> Result<Exit, String> {
    // First, so a stop that comes while anything below starts still ends cleanly.
    let shutdown =
        control::termination().map_err(|e| format!("could not watch for signals: {e}"))?;
    let listener = tokio::net::UnixListener::from_std(listener)
        .map_err(|e| format!("could not use the socket: {e}"))?;
    // Cookie folders an earlier engine left behind when it was killed mid-run: each holds a
    // copy of the session.
    if let Ok(dir) = paths::runtime_dir() {
        ytdlp::sweep_stale(&dir);
    }
    let backend = backend()?;
    let sink: Box<dyn Sink> = if null_sink {
        Box::new(NullSink::realtime())
    } else {
        Box::new(PipeWireSink::new())
    };
    let player = AudioPlayer::spawn(sink);
    let (mut engine, cmds, events) = Engine::new(backend.clone(), backend.clone(), player);
    // Every song heard counts in the account's YouTube Music history, as with the official
    // player (its pings go through the same lazily loaded session).
    engine.report_with(Reporter::new(backend.clone()));
    // The queue, song and second from before the restart (paused: resume never plays by
    // itself), and saving from now on. Without a state folder the engine still plays; it
    // just starts fresh each time.
    let mut lyrics_offsets = None;
    match paths::state_dir() {
        Ok(dir) => {
            if let Some(saved) = state::load(&dir) {
                engine.restore(saved);
            }
            // The lyrics shifts the user set per song, in a file of their own beside it.
            lyrics_offsets = Some(Arc::new(ytmfast::offsets::LyricsOffsets::open(&dir)));
            engine.save_with(state::Writer::spawn(dir));
        }
        Err(e) => eprintln!(
            "ytmfast: no state folder ({:?}); the queue won't survive a restart",
            e.kind()
        ),
    }
    // MPRIS on the session bus, started inside `control::run` next to the socket. Without a
    // session bus it logs one line and the socket carries on alone.
    // The socket's browsing commands go through the same lazily loaded session.
    // The lyrics services get their own client (`lyrics::web`): three hosts, nothing of the
    // session.
    let options = control::Options {
        mpris: Some(ytmfast::mpris::Bus::Session),
        browser: Some(backend),
        lyrics_web: Some(Arc::new(ytmfast::lyrics::HttpWeb::new())),
        lyrics_offsets,
        idle: (!stay).then(control::idle::IdlePolicy::default),
        ..control::Options::default()
    };
    Ok(control::run(listener, engine, cmds, events, options, shutdown).await)
}

async fn play_track(args: PlayArgs) -> Result<(), String> {
    let resolver: Arc<dyn Resolver> = backend()?;

    ytmfast::trace::play(&args.video_id);
    let stream = resolver.resolve(&args.video_id).await.map_err(describe)?;
    ytmfast::trace::mark("link resolved");
    println!("{}", song_line(&stream.meta, &args.video_id));
    let gain = loudness_gain(stream.loudness_db);
    let mime = stream.mime.clone();
    let length_hint = Some(f64::from(stream.meta.length_seconds)).filter(|s| *s > 0.0);

    // A link that stops working mid-song is replaced by a fresh one, never a cached one
    // (ruling R2).
    let relink: Relink = {
        let resolver = resolver.clone();
        let id = args.video_id.clone();
        Box::new(move || {
            let resolver = resolver.clone();
            let id = id.clone();
            Box::pin(async move { resolver.resolve_fresh(&id).await.map(|s| s.url) })
        })
    };
    let buffer = TrackBuffer::start(stream, relink);

    let sink: Box<dyn Sink> = if args.null_sink {
        Box::new(NullSink::realtime())
    } else {
        Box::new(PipeWireSink::new())
    };
    let player = AudioPlayer::spawn(sink);
    let events = player.events();
    player.load(buffer.reader(), &mime, gain, 0.0, length_hint);
    player.play();
    // The wait, and dropping the player (which joins the audio thread), happen off this
    // runtime's one thread: the download task runs on it, and the audio thread may be blocked
    // reading bytes that only that task can deliver. (Dropping the player also cancels its
    // reader, so the join can't wait on the network either way.)
    let seconds = args.seconds;
    let outcome = tokio::task::spawn_blocking(move || {
        let outcome = wait_for_end(&events, seconds);
        drop(player);
        outcome
    })
    .await
    .map_err(|_| "the wait for the song failed".to_string())?;
    drop(buffer);
    outcome
}

/// "Title - Artist", leaving out what is missing; the video id when there is no title.
fn song_line(meta: &TrackMeta, video_id: &str) -> String {
    match (meta.title.is_empty(), meta.artist.is_empty()) {
        (false, false) => format!("{} - {}", meta.title, meta.artist),
        (false, true) => meta.title.clone(),
        (true, _) => video_id.to_string(),
    }
}

/// Waits for the song to end: `Ok` at its end or once `seconds` have passed, `Err` with the
/// message of an audio error.
fn wait_for_end(events: &Receiver<AudioEvent>, seconds: Option<f64>) -> Result<(), String> {
    let gone = || "the audio thread stopped".to_string();
    let deadline = seconds.map(|s| Instant::now() + Duration::from_secs_f64(s));
    loop {
        let event = match deadline {
            Some(d) => match events.recv_deadline(d) {
                Ok(e) => e,
                Err(RecvTimeoutError::Timeout) => return Ok(()),
                Err(RecvTimeoutError::Disconnected) => return Err(gone()),
            },
            None => events.recv().map_err(|_| gone())?,
        };
        match event {
            AudioEvent::Ended => return Ok(()),
            AudioEvent::Error(e) => return Err(e.to_string()),
            AudioEvent::Loading
            | AudioEvent::Advanced(_)
            | AudioEvent::Started
            | AudioEvent::Paused
            | AudioEvent::Resumed
            | AudioEvent::VolumeChanged(_) => {}
        }
    }
}

fn main() -> ExitCode {
    // Read once, before anything can play.
    ytmfast::trace::init_from_env();
    match parse(std::env::args().skip(1)) {
        Command::Daemon { null_sink, stay } => daemon(null_sink, stay),
        Command::ImportSession { source, profile } => import_session(source, profile),
        Command::Play(args) => play(args),
        Command::PrepPlayer => prep::child_main(),
        Command::SolvePlayer => child::child_main(),
        Command::Version => {
            println!("ytmfast {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Help => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Command::Usage => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Command {
        parse(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn the_import_says_it_stopped_the_engine_not_restarted_it() {
        // `import-session` asks the engine to quit; nothing restarts it by itself.
        assert!(ENGINE_STOPPED.starts_with("Stopped the running engine"));
        assert!(!ENGINE_STOPPED.contains("Restarted"));
    }

    #[test]
    fn cli_parses_subcommands() {
        let d = |null_sink, stay| Command::Daemon { null_sink, stay };
        assert_eq!(p(&["daemon"]), d(false, false));
        assert_eq!(p(&["daemon", "--null-sink"]), d(true, false));
        assert_eq!(p(&["daemon", "--stay"]), d(false, true));
        assert_eq!(p(&["daemon", "--stay", "--null-sink"]), d(true, true));
        assert_eq!(p(&["daemon", "--null-sink", "--stay"]), d(true, true));
        assert_eq!(p(&["daemon", "--stay", "--stay"]), Command::Usage);
        assert_eq!(p(&["daemon", "--wat"]), Command::Usage);
        assert_eq!(p(&["import-session"]), import(Source::PearDesktop, None));
        assert_eq!(
            p(&["import-session", "--profile", "/x/YouTube Music"]),
            import(Source::PearDesktop, Some("/x/YouTube Music"))
        );
        assert_eq!(
            p(&["import-session", "--browser", "brave-origin"]),
            import(Source::BraveOrigin, None)
        );
        // Options in either order.
        for args in [
            &[
                "import-session",
                "--browser",
                "brave-origin",
                "--profile",
                "/b/Default",
            ][..],
            &[
                "import-session",
                "--profile",
                "/b/Default",
                "--browser",
                "brave-origin",
            ],
        ] {
            assert_eq!(
                p(args),
                import(Source::BraveOrigin, Some("/b/Default")),
                "{args:?}"
            );
        }
        assert_eq!(
            p(&["play", "dQw4w9WgXcQ"]),
            Command::Play(play("dQw4w9WgXcQ"))
        );
        assert_eq!(p(&["--version"]), Command::Version);
        assert_eq!(p(&["-V"]), Command::Version);
        assert_eq!(p(&["--help"]), Command::Help);
        assert_eq!(p(&["-h"]), Command::Help);
    }

    fn import(source: Source, profile: Option<&str>) -> Command {
        Command::ImportSession {
            source,
            profile: profile.map(PathBuf::from),
        }
    }

    fn play(id: &str) -> PlayArgs {
        PlayArgs {
            video_id: id.into(),
            null_sink: false,
            seconds: None,
        }
    }

    #[test]
    fn cli_parses_play_options() {
        assert_eq!(
            p(&["play", "dQw4w9WgXcQ", "--null-sink"]),
            Command::Play(PlayArgs {
                null_sink: true,
                ..play("dQw4w9WgXcQ")
            })
        );
        assert_eq!(
            p(&["play", "--seconds", "2.5", "--null-sink", "dQw4w9WgXcQ"]),
            Command::Play(PlayArgs {
                null_sink: true,
                seconds: Some(2.5),
                ..play("dQw4w9WgXcQ")
            })
        );
        for bad in [
            &["play", "id", "--seconds"][..],
            &["play", "id", "--seconds", "x"],
            &["play", "id", "--seconds", "0"],
            &["play", "id", "--seconds", "-1"],
            &["play", "id", "--seconds", "inf"],
            &["play", "id", "--null-sink", "--null-sink"],
            &["play", "--null-sink"],
            &["play", "id", "--loud"],
        ] {
            assert_eq!(p(bad), Command::Usage, "{bad:?}");
        }
    }

    #[test]
    fn song_line_leaves_out_what_is_missing() {
        let meta = |t: &str, a: &str| TrackMeta {
            title: t.into(),
            artist: a.into(),
            ..Default::default()
        };
        assert_eq!(song_line(&meta("Song", "Artist"), "id"), "Song - Artist");
        assert_eq!(song_line(&meta("Song", ""), "id"), "Song");
        assert_eq!(song_line(&meta("", ""), "dQw4w9WgXcQ"), "dQw4w9WgXcQ");
    }

    #[test]
    fn waiting_ends_on_ended_error_or_time() {
        let (tx, rx) = crossbeam_channel::unbounded();
        tx.send(AudioEvent::Started).unwrap();
        tx.send(AudioEvent::Ended).unwrap();
        assert_eq!(wait_for_end(&rx, None), Ok(()));

        tx.send(AudioEvent::Error(Error::StreamFailed("x".into())))
            .unwrap();
        assert_eq!(wait_for_end(&rx, None), Err("stream failed: x".into()));

        // Nothing comes: --seconds stops it.
        let t = std::time::Instant::now();
        assert_eq!(wait_for_end(&rx, Some(0.1)), Ok(()));
        assert!(t.elapsed() >= std::time::Duration::from_millis(100));

        drop(tx);
        assert!(
            wait_for_end(&rx, None).is_err(),
            "the audio thread went away"
        );
    }

    #[test]
    fn cli_rejects_bad_usage() {
        assert_eq!(p(&[]), Command::Usage);
        assert_eq!(p(&["frobnicate"]), Command::Usage);
        assert_eq!(p(&["play"]), Command::Usage);
        assert_eq!(p(&["play", "a", "b"]), Command::Usage);
        assert_eq!(p(&["daemon", "extra"]), Command::Usage);
        assert_eq!(p(&["daemon", "--null-sink", "--null-sink"]), Command::Usage);
        assert_eq!(p(&["import-session", "--profile"]), Command::Usage);
        assert_eq!(p(&["import-session", "/x"]), Command::Usage);
        assert_eq!(p(&["import-session", "--browser"]), Command::Usage);
        assert_eq!(p(&["import-session", "--browser", "brave"]), Command::Usage);
        assert_eq!(
            p(&["import-session", "--browser", "firefox"]),
            Command::Usage
        );
        assert_eq!(
            p(&[
                "import-session",
                "--browser",
                "brave-origin",
                "--browser",
                "brave-origin"
            ]),
            Command::Usage
        );
        assert_eq!(
            p(&["import-session", "--profile", "/a", "--profile", "/b"]),
            Command::Usage
        );
    }

    #[test]
    fn import_needs_a_sign_in_cookie() {
        use ytmfast::auth::Cookie;
        let cookie = |domain: &str, name: &str| Cookie {
            domain: domain.into(),
            name: name.into(),
            value: "fake-value".into(),
            path: "/".into(),
            secure: true,
            expires_utc: None,
        };
        // A visitor's cookies only: YouTube cookies, but nothing to sign a request with.
        let visitor = Session {
            cookies: vec![
                cookie(".youtube.com", "VISITOR_INFO1_LIVE"),
                cookie(".youtube.com", "YSC"),
            ],
            account: None,
            browser_stamp: None,
        };
        assert!(!has_sign_in(&visitor));
        // A SAPISID for another domain doesn't sign youtube.com requests.
        let google_only = Session {
            cookies: vec![cookie(".google.com", "SAPISID")],
            account: None,
            browser_stamp: None,
        };
        assert!(!has_sign_in(&google_only));
        let signed_in = Session {
            cookies: vec![cookie(".youtube.com", "SAPISID")],
            account: None,
            browser_stamp: None,
        };
        assert!(has_sign_in(&signed_in));
    }

    #[test]
    fn a_renewed_session_must_be_the_same_account() {
        let account = |id: Option<&str>| Account {
            name: "Fake Person".into(),
            channel_id: id.map(str::to_owned),
        };
        let want = "UCfakefakefakefakefake00";
        let renewed = same_account(Session::default(), &account(Some(want)), want).unwrap();
        assert_eq!(renewed.account.as_deref(), Some(want));
        // Another account (a name can be shared, the channel can't), or none found.
        for other in [Some("UCotherotherotherother00"), None] {
            assert!(same_account(Session::default(), &account(other), want).is_err());
        }
    }

    #[test]
    fn default_profile_follows_electron() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        assert_eq!(
            default_profile_in(&env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/.config/YouTube Music"))
        );
        assert_eq!(
            default_profile_in(&env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/c")])),
            Some(PathBuf::from("/c/YouTube Music"))
        );
        // A relative XDG value is invalid by the spec and ignored.
        assert_eq!(
            default_profile_in(&env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "rel")])),
            Some(PathBuf::from("/h/.config/YouTube Music"))
        );
        assert_eq!(default_profile_in(&env(&[])), None);
    }

    #[test]
    fn default_brave_origin_profile_follows_chromium() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        assert_eq!(
            default_brave_origin_profile_in(&env(&[("HOME", "/h")])),
            Some(PathBuf::from(
                "/h/.config/BraveSoftware/Brave-Origin/Default"
            ))
        );
        assert_eq!(
            default_brave_origin_profile_in(&env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/c")])),
            Some(PathBuf::from("/c/BraveSoftware/Brave-Origin/Default"))
        );
        assert_eq!(default_brave_origin_profile_in(&env(&[])), None);
    }

    #[test]
    fn an_unreadable_brave_cookie_file_is_said_once_until_it_reads_again() {
        let failed = || {
            Err(Error::Internal(
                "could not read the Cookies database".into(),
            ))
        };
        let brave = BraveRenew::new(PathBuf::new());
        let line = brave.news(&failed()).expect("the first failure is said");
        assert!(
            line.contains("could not read the Cookies database"),
            "{line}"
        );
        // Brave rewrites the file twice a minute: the same news again is no news.
        assert_eq!(brave.news(&failed()), None);
        assert_eq!(brave.news(&Ok(None)), None);
        assert!(brave.news(&failed()).is_some());
    }

    #[test]
    fn a_damaged_brave_cookie_file_has_no_stamp_and_is_noted() {
        let profile = tempfile::tempdir().unwrap();
        std::fs::write(profile.path().join("Cookies"), "not a database").unwrap();
        let brave = BraveRenew::new(profile.path().to_owned());
        assert_eq!(brave.stamp(), None);
        assert!(*brave.read_failed.lock().unwrap());
    }
}
