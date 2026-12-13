//! The engine: one task that owns what is playing, takes commands, and reports state.
//!
//! Commands come in on an mpsc channel; state, position and errors go out on a broadcast
//! channel, so the socket and MPRIS can each listen. The engine never waits on the network
//! or on the audio thread: a play's link is resolved in its own task, and the audio thread is
//! driven through `AudioPlayer`'s command channel. (The audio thread can be blocked for a
//! while opening a track whose first bytes haven't arrived; nothing here waits for it.)
//!
//! The engine also drives the queue (`crate::queue`): a play fills it from YouTube Music's
//! `next` (a `QueueSource`), a song's end plays the next item, an unplayable song is skipped,
//! the next song's link is prefetched halfway through the current one, and radio songs are
//! fetched when the queue is about to run out.
//!
//! Gapless: 10 s before the current song's end (or at once, for a song with less left), the
//! next item's link is resolved (already cached by the prefetch), its download started and
//! handed to the audio thread (`AudioPlayer::preload`). The audio thread plays it right after
//! the current one and says `Advanced` when its first frame is heard; the engine then makes
//! it current without a load. Any queue change that changes the next item drops the preload
//! (and preloads the new next one when it is time).
//!
//! Four counters keep late news out of the state:
//! - every play gets a generation number, and a resolve that comes back for an older one is
//!   dropped (its task is aborted too, but an answer already in the channel isn't);
//! - every new queue gets a queue generation, and a queue page that comes back for an older
//!   queue is dropped the same way;
//! - every load handed to the audio thread is counted, and so is every `AudioEvent::Loading`
//!   it sends back; until they match, its events are about an earlier track and are dropped;
//! - every preload's resolve gets a preload generation, and every preload handed to the audio
//!   thread its id: an `Advanced` for any other id is about a preload the engine dropped.
//!
//! The state follows the commands (pause is paused at once), except that a song only turns
//! `Playing` when the audio thread says it started: until then it is `Buffering`.
//!
//! Play reports (`crate::report`): every play of a song that is heard (its `Started`, or its
//! `Advanced` for a gapless handover) gets its own report, told about the position ticks,
//! pauses, resumes and seeks, and ended wherever the song stops being the one playing.

use std::collections::HashMap;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::{Instant, Interval, MissedTickBehavior};

use async_trait::async_trait;

use crate::audio::decode::loudness_gain;
use crate::audio::fetch::{Relink, TrackBuffer};
use crate::audio::player::{AudioEvent, AudioPlayer};
use crate::browse::{Endpoint, LikeStatus};
use crate::error::Error;
use crate::innertube::{Innertube, NextPage, NextRequest, SongItem, SongNext};
use crate::queue::{AddAt, Previous, Queue, QueueItem, Repeat};
use crate::report::{self, PlayReport, Reporter};
use crate::state::{self, Saved, Writer};
use crate::streams::{Resolver, Stream, TrackMeta};
use url::Url;

mod clear;
mod sleep;

pub use sleep::{SLEEP_MAX, SleepKind, SleepSet, SleepView};

/// Where the queue's songs come from: YouTube Music's `next` (`Innertube::next`) in
/// production; a trait so the engine's tests can answer with their own pages. Used as
/// `Arc<dyn QueueSource>`, hence async-trait (ruling R1).
///
/// Also the account's per-song calls that go with what plays: a song's like status (with its
/// Lyrics tab, from the same answer), and liking it. The same `next` request, and the same
/// session, as the queue.
#[async_trait]
pub trait QueueSource: Send + Sync {
    async fn next(&self, req: NextRequest) -> Result<NextPage, Error>;
    /// The song's own `next`, read for its like status and Lyrics tab (`Innertube::song_next`).
    async fn song_next(&self, video_id: &str) -> Result<SongNext, Error>;
    /// Sets the song's like status (`Innertube::like`).
    async fn like(&self, video_id: &str, status: LikeStatus) -> Result<(), Error>;
}

/// The inherent methods, not these.
#[async_trait]
impl QueueSource for Innertube {
    async fn next(&self, req: NextRequest) -> Result<NextPage, Error> {
        Innertube::next(self, req).await
    }

    async fn song_next(&self, video_id: &str) -> Result<SongNext, Error> {
        Innertube::song_next(self, video_id).await
    }

    async fn like(&self, video_id: &str, status: LikeStatus) -> Result<(), Error> {
        Innertube::like(self, video_id, status).await
    }
}

/// What the socket and MPRIS ask of the engine.
#[derive(Debug)]
pub enum EngineCmd {
    /// A new queue, or the one there is.
    ///
    /// - `playlist_id` (an album or a playlist): its songs become the queue, starting at
    ///   `video_id` if given (it plays at once, before the list arrives), else at `index`.
    /// - `video_id` alone: that song plays at once, and its radio fills the queue behind it.
    /// - Neither: resume what is loaded, or play the current song again once it has ended
    ///   (from where it stopped, after a mid-song error); songs queued with none current yet
    ///   play from the first; with an empty queue, Liked songs.
    ///
    /// A list with no `video_id` or `index` starts at a random song while shuffle is on.
    ///
    /// `start_seconds` is where the first song starts.
    ///
    /// `params` is a play endpoint's opaque `params` (`EngineCmd::play_endpoint`), sent with
    /// the queue's first `next` request: YouTube picks the queue's flavour by it (an artist's
    /// shuffle, say). The step 2 form never has one.
    Play {
        video_id: Option<String>,
        playlist_id: Option<String>,
        index: Option<usize>,
        params: Option<String>,
        start_seconds: f64,
    },
    Pause,
    Toggle,
    /// A seek at or past the song's end acts like `Next`.
    Seek(f64),
    /// 0.0 to 1.0 (clamped).
    Volume(f32),
    Status(oneshot::Sender<Status>),
    Next,
    /// Restarts the song when more than 3 s in, else plays the item before.
    Previous,
    QueueGet(oneshot::Sender<QueueView>),
    /// `added` answers false, with nothing added, when the songs would take the queue past
    /// `queue::MAX_ITEMS` (the socket refuses the request).
    QueueAdd {
        songs: Vec<SongItem>,
        at: AddAt,
        added: oneshot::Sender<bool>,
    },
    /// By queue id.
    QueueRemove(u64),
    /// Plays the item with this queue id.
    QueueJump(u64),
    /// Moves the item with this queue id to `index` in the play order.
    QueueMove {
        id: u64,
        index: usize,
    },
    Shuffle(bool),
    Repeat(Repeat),
    /// The play epoch now: how many commands that pick what plays (`Play`, `QueueJump`,
    /// `Next`, `Previous`, a `Seek` at or past the end, a `QueueRemove` of the current song,
    /// from any client or MPRIS) the engine has taken. A `Play` with no id and a `Toggle` count
    /// only from Stopped, where they start something; otherwise they resume or pause. Asked through the command channel, so the answer counts every such
    /// command sent before it (rulings P7, P9).
    PlayEpoch(oneshot::Sender<u64>),
    /// A play decided on at `epoch` and sent later (`playPage`, whose page had to load
    /// first): it goes in only when no command that picks what plays came in since, so it
    /// never overrides the user's newer choice (ruling P7). `played` answers whether it did.
    /// `play` is an `EngineCmd::Play`; anything else is dropped.
    PlayIfLatest {
        epoch: u64,
        play: Box<EngineCmd>,
        played: oneshot::Sender<bool>,
    },
    /// Sets a song's like status: `video_id`'s, else the song the status shows. Answered in
    /// `reply` once YouTube took it (or refused it); the request runs off the engine loop. On
    /// success the song's status is known from then on (`Status::liked`, at once when it is
    /// the song shown), unless a newer like for the song was sent meanwhile: the last one
    /// sent wins. A failure goes back in `reply` alone, never as an error event: it is the
    /// asker's news. `BadRequest` when no song is named and none is shown (Review Focus 4), or
    /// the id is malformed.
    Like {
        video_id: Option<String>,
        status: LikeStatus,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    /// Silences the output (its volume to 0) and keeps `Status::volume` for unmuting; `false`
    /// puts that volume back. Setting the volume while muted (`Volume`, or a mixer) unmutes.
    Mute(bool),
    /// Takes every song after the current one out of the queue (the song playing keeps
    /// playing). Answers how many it took out; they can be put back for a few seconds
    /// (`QueueUndo`). See `clear.rs`.
    QueueClear {
        reply: oneshot::Sender<usize>,
    },
    /// Puts back what the last `QueueClear` took out, if nothing has changed the queue since
    /// and `clear::UNDO_FOR` has not passed. Answers how many came back (0 for none).
    QueueUndo {
        reply: oneshot::Sender<usize>,
    },
    /// Sets the sleep timer, or turns it off. See `sleep.rs`.
    Sleep(SleepSet),
    /// What the per-song cache knows of the song's Lyrics tab, learned from a `next` that
    /// named the song (its queue's, or its like lookup's): the socket's `lyrics` then needs no
    /// `next` of its own (ruling P6's carry). `None` when nothing is known.
    LyricsTab {
        video_id: String,
        reply: oneshot::Sender<Option<KnownTab>>,
    },
    /// A song's own `next` that the socket's `lyrics` had to make: its Lyrics tab and like
    /// status are kept as the like lookup's would be, so that song needs no lookup either.
    LearnSong {
        video_id: String,
        next: SongNext,
    },
    /// What the lyrics services are told of a song (its title, artists, album and length):
    /// the shown song's as the state has them, else a queued song's from its item. `None` for
    /// a song the engine doesn't have, which then gets YouTube Music's lyrics only.
    ///
    /// With `wait`, a song that is the current one but whose details are not known yet (a play
    /// by id, or a list's first song, before its link or its list lands) is answered once they
    /// are, or once another song is current; the asker bounds the wait (`control::lyrics`).
    /// Without it, the answer is what is known now.
    LyricsSong {
        video_id: String,
        wait: bool,
        reply: oneshot::Sender<Option<crate::lyrics::SongFacts>>,
    },
    Quit,
}

/// A song's Lyrics tab as the engine learned it: the lyrics page's browse id, or `None` for a
/// song whose `next` had no Lyrics tab, and when that was learned. A "no tab" grows stale
/// (YouTube adds lyrics to songs later), so its asker weighs it by `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownTab {
    pub page: Option<String>,
    pub at: Instant,
}

impl EngineCmd {
    /// The play for a row's (or a page header's) play endpoint, already cleaned
    /// (`browse::Endpoint`):
    /// - a `watchEndpoint` with a `playlistId` plays that list, at its `videoId` when it has
    ///   one (else at its `index`), with its `params`;
    /// - a `watchEndpoint` with only a `videoId` plays the song and its radio, exactly as a
    ///   play by id does (step 2). Its `params` are dropped: on a lone song they are YouTube's
    ///   player flavour for that song, not a list's, and the radio is asked for as always;
    /// - a `watchPlaylistEndpoint` plays the list from its start, with its `params`.
    ///
    /// `None` for a watch endpoint with neither id, which `Endpoint` never holds after cleaning
    /// but its public fields allow: playing it would resume whatever was loaded instead.
    pub fn play_endpoint(endpoint: Endpoint) -> Option<EngineCmd> {
        let (video_id, playlist_id, index, params) = match endpoint {
            Endpoint::Watch(w) => match (w.video_id, w.playlist_id) {
                (None, None) => return None,
                (Some(v), None) => (Some(v), None, None, None),
                (v, Some(p)) => (v, Some(p), w.index, w.params),
            },
            Endpoint::WatchPlaylist(w) => (None, Some(w.playlist_id), None, w.params),
        };
        Some(EngineCmd::Play {
            video_id,
            playlist_id,
            // u32 always fits a usize on the targets ytmfast builds for (64-bit Linux).
            index: index.and_then(|i| usize::try_from(i).ok()),
            params,
            start_seconds: 0.0,
        })
    }
}

/// The queue as the widgets see it: the `queue` event's fields, and `QueueGet`'s reply.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueView {
    /// In play order (the shuffled order while shuffle is on). Shared, not copied: the
    /// broadcast channel clones every event once per listener, and a radio queue runs to
    /// hundreds of items.
    pub items: Arc<[QueueItem]>,
    pub current_id: Option<u64>,
    pub shuffle: bool,
    pub repeat: Repeat,
    /// The revision of the queue event this view matches (`Engine::queue_rev`).
    pub rev: u64,
}

/// What the engine reports.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    State(Status),
    /// Once a second while playing, and right after every seek. `seeked` is true only for a
    /// seek's own event (MPRIS sends `Seeked` for those, and never for ticks).
    Position {
        seconds: f64,
        seeked: bool,
    },
    /// The queue, on every change: songs added, removed or moved, a new current item, shuffle
    /// or repeat.
    Queue {
        items: Arc<[QueueItem]>,
        current_id: Option<u64>,
        shuffle: bool,
        repeat: Repeat,
        /// One higher than the previous queue event's (the first is 1; ruling P16). A client
        /// can get an older queue line after a newer one (a buffered event after `watch`, an
        /// event after a `queue.get` reply), and drops any below the newest it has seen.
        rev: u64,
    },
    /// `code` is `Error::code()`; `message` its `Display`, which never holds a link (R6).
    Error {
        code: &'static str,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    Playing,
    Paused,
    Buffering,
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub state: PlayState,
    /// The current song, or the last one once it has ended (so the bar can still show it).
    pub video_id: Option<String>,
    /// From the queue item when it has details (at once); else known once the song's link
    /// is resolved.
    pub meta: Option<TrackMeta>,
    /// The current song's album, from its queue item.
    pub album: Option<String>,
    /// The current song's album browse id, from its queue item; `""` when it has none.
    pub album_id: String,
    /// The current song's queue id.
    pub queue_id: Option<u64>,
    pub position: f64,
    /// 0.0 to 1.0 (the socket turns it into a percent). While muted, the volume unmuting
    /// goes back to (and what MPRIS shows: it has no mute of its own).
    pub volume: f32,
    /// The output is silenced, with `volume` kept.
    pub muted: bool,
    pub shuffle: bool,
    pub repeat: Repeat,
    /// The like status of the song shown (`video_id`): `None` until known, from the queue's
    /// `next` answer when it named the song, else a request of its own when the song starts
    /// (ruling P1), or from a like.
    pub liked: Option<LikeStatus>,
    /// The sleep timer, when one is set (`EngineCmd::Sleep`): worked out when the status is
    /// taken, so the time left in it is the time left then.
    pub sleep: Option<SleepView>,
}

/// Starts a track's download. `TrackBuffer::start` in production; tests swap in one that
/// allows their local server (ruling R7).
type Starter = Box<dyn Fn(Stream, Relink) -> TrackBuffer + Send + Sync>;

/// How many events a slow listener may fall behind before it misses some.
const EVENTS_CAPACITY: usize = 64;

/// How many commands may wait for the engine.
const COMMANDS_CAPACITY: usize = 32;

const TICK: Duration = Duration::from_secs(1);

/// The playlist a play with nothing at all starts: the user's Liked songs.
const LIKED_SONGS: &str = "LM";

/// A song's radio is the playlist `RDAMVM` + its id, asked for together with the id.
const RADIO_PREFIX: &str = "RDAMVM";

/// The next song is preloaded this long before the current one ends (Global Constraints).
const PRELOAD_LEAD_SECS: f64 = 10.0;

/// While playing, the state is saved every this many position ticks (30 s; Global
/// Constraints), so a crash or a power loss loses at most that much of the song.
const SAVE_EVERY_TICKS: u32 = 30;

/// A volume, mute, seek, shuffle or repeat change is saved this long after the last one (a
/// trailing-edge debounce): a volume drag sends several changes a second, and each save is a
/// full rewrite of state.json with two fsyncs. A pause, stop, quit or song change saves at
/// once and takes the pending changes with it; the 30 s save while playing does too.
const SAVE_DEBOUNCE: Duration = Duration::from_secs(2);

/// How many songs' like statuses (and Lyrics tabs) are kept (the last learned), so a song
/// played again (or gone back to) needs no new request.
const LIKES_KEPT: usize = 100;

/// Songs that may fail back to back before the skipping stops (sooner if a whole queue's
/// worth failed first). On 2026-11-27 every song failed and the engine went on through 35 of
/// a 145-song queue in two minutes, about a hundred requests on the user's session; that
/// morning YouTube bot-checked the session. Five still skips a single bad song or two, and
/// keeps a bad patch to about fifteen requests (the owner's pick).
const MAX_FAILS_IN_A_ROW: usize = 5;

/// How long a quit waits for its last save: long enough for any working disk, short enough
/// that a hung one can't hold up `systemctl stop` (whose own limit is far longer).
const LAST_SAVE_WAIT: Duration = Duration::from_secs(2);

/// A finished resolve, tagged with the play it was for.
struct Resolved {
    generation: u64,
    result: Result<Stream, Error>,
}

/// A finished preload resolve, tagged with the preload it was for.
struct Preresolved {
    generation: u64,
    result: Result<Stream, Error>,
}

/// A song's download and how to decode it: all the audio thread needs to play it.
#[derive(Clone)]
struct Source {
    buffer: TrackBuffer,
    video_id: String,
    mime: String,
    gain: f32,
    length_hint: Option<f64>,
    /// The details from its link.
    meta: TrackMeta,
}

/// The next item, made ready before the current one ends.
struct Preload {
    /// The queue item it is for: it is dropped once that is no longer the next.
    queue_id: u64,
    state: PreloadState,
}

enum PreloadState {
    Resolving {
        generation: u64,
        task: AbortHandle,
    },
    /// Handed to the audio thread under this id (`AudioEvent::Advanced`).
    Ready {
        ticket: u64,
        source: Source,
    },
    /// Its link failed: not asked again for this item, whose own turn reports it.
    Failed,
}

impl Preload {
    #[cfg(test)]
    fn resolving(&self) -> bool {
        matches!(self.state, PreloadState::Resolving { .. })
    }

    #[cfg(test)]
    fn ticket(&self) -> Option<u64> {
        match self.state {
            PreloadState::Ready { ticket, .. } => Some(ticket),
            _ => None,
        }
    }
}

/// A finished queue request, tagged with the queue it was for (`Engine::queue_generation`).
struct Paged {
    queue_generation: u64,
    /// More radio songs for the end of the queue, rather than a play's whole queue.
    refill: bool,
    /// The song the request named, which its answer's like status is for (`NextPage::like`).
    video_id: Option<String>,
    result: Result<NextPage, Error>,
}

/// The like statuses (and Lyrics tabs) learned lately, by video id: the last `LIKES_KEPT`
/// songs. A small list, looked through in order: at 100 short ids a scan is well under a
/// microsecond, about once per song, and the list itself is the order to drop the oldest by
/// (a map would need a second one).
///
/// The tab rides here because it comes in the same `next` answer as the status: keeping the
/// two together is what lets lyrics skip that request (ruling P6's carry).
#[derive(Default)]
struct Likes(std::collections::VecDeque<KnownLike>);

struct KnownLike {
    video_id: String,
    /// `None` while only the song's tab is known (the answer had no like button for it).
    status: Option<LikeStatus>,
    /// Set by a like the user made here. YouTube's answers never replace it: one sent before
    /// the like (a queue fetch already on its way) would put the old status back.
    ours: bool,
    /// `None` until a `next` that named the song came back.
    tab: Option<KnownTab>,
}

impl Likes {
    fn get(&self, video_id: &str) -> Option<LikeStatus> {
        self.find(video_id).and_then(|k| k.status)
    }

    fn tab(&self, video_id: &str) -> Option<KnownTab> {
        self.find(video_id).and_then(|k| k.tab.clone())
    }

    fn find(&self, video_id: &str) -> Option<&KnownLike> {
        self.0.iter().find(|k| k.video_id == video_id)
    }

    /// Keeps `status` for `video_id`, newest last; false when an earlier like of the user's
    /// stands instead (`KnownLike::ours`).
    fn learn(&mut self, video_id: &str, status: LikeStatus, ours: bool) -> bool {
        let mut entry = self.take(video_id);
        if entry.ours && !ours {
            self.put(entry);
            return false;
        }
        entry.status = Some(status);
        entry.ours = ours;
        self.put(entry);
        true
    }

    /// Keeps the song's Lyrics tab (`None`: it has none), learned now; newest last. A "no
    /// tab" never replaces a known tab: an answer without one (a thinner `next`, or the song
    /// in another list's context) says less than the one that had it, and the lyrics would
    /// go missing until the "no tab" grew stale.
    fn learn_tab(&mut self, video_id: &str, page: Option<String>) {
        let mut entry = self.take(video_id);
        let known = entry.tab.as_ref().is_some_and(|t| t.page.is_some());
        if page.is_some() || !known {
            entry.tab = Some(KnownTab {
                page,
                at: Instant::now(),
            });
        }
        self.put(entry);
    }

    /// The song's entry, out of the list (a blank one when it had none).
    fn take(&mut self, video_id: &str) -> KnownLike {
        match self.0.iter().position(|k| k.video_id == video_id) {
            Some(at) => self
                .0
                .remove(at)
                .unwrap_or_else(|| KnownLike::blank(video_id)),
            None => KnownLike::blank(video_id),
        }
    }

    /// Back in, as the newest; the oldest goes past `LIKES_KEPT`.
    fn put(&mut self, entry: KnownLike) {
        self.0.push_back(entry);
        if self.0.len() > LIKES_KEPT {
            self.0.pop_front();
        }
    }
}

impl KnownLike {
    fn blank(video_id: &str) -> KnownLike {
        KnownLike {
            video_id: video_id.into(),
            status: None,
            ours: false,
            tab: None,
        }
    }
}

/// A like request's news, back from its task.
enum LikeNews {
    /// A song's status, asked for when it started; `generation` is `Engine::liked_generation`
    /// then, and an answer for an older one is dropped.
    Looked {
        generation: u64,
        video_id: String,
        result: Result<SongNext, Error>,
    },
    /// A like, done or refused; `reply` is the asker's. `seq` is its number
    /// (`Engine::like_seq`).
    Set {
        seq: u64,
        video_id: String,
        status: LikeStatus,
        result: Result<(), Error>,
        reply: oneshot::Sender<Result<(), Error>>,
    },
}

/// A play's queue that is still being fetched.
struct PendingLoad {
    /// The song the play named. It plays at once, alone in the queue until the list arrives.
    seed: Option<String>,
    /// Where to start when there is no seed (or the seed is found at that index).
    index: Option<usize>,
    /// Where the first song starts when there is no seed.
    start: f64,
    /// The play named a playlist, so failing to fetch it is news for the user. A lone song's
    /// radio is a background extra: it failing just leaves the song alone in the queue.
    report_errors: bool,
    /// Songs the user added while the list was on its way, by queue id, and where. The list
    /// replaces the queue when it lands; these are put back (`Engine::keep_added`), so they
    /// aren't lost and the one playing keeps its queue id.
    added: HashMap<u64, AddAt>,
    /// The song the request names (a lone song's radio): its answer carries that song's like
    /// status, so the song asks for none of its own while it is on the way.
    like_for: Option<String>,
}

/// The songs added while a play's list was on its way that are still in the queue, in play
/// order, sorted by where they go once it lands.
#[derive(Default)]
struct Kept {
    /// Up to and including the current item, when that is one of them: heard, or playing.
    played: Vec<QueueItem>,
    /// Still to come, added with `next` (right after the current song).
    next: Vec<QueueItem>,
    /// Still to come, added with `end`.
    end: Vec<QueueItem>,
}

pub struct Engine {
    resolver: Arc<dyn Resolver>,
    source: Arc<dyn QueueSource>,
    queue: Queue,
    player: AudioPlayer,
    start_buffer: Starter,
    commands: mpsc::Receiver<EngineCmd>,
    events: broadcast::Sender<EngineEvent>,
    resolved_tx: mpsc::UnboundedSender<Resolved>,
    resolved_rx: mpsc::UnboundedReceiver<Resolved>,
    pages_tx: mpsc::UnboundedSender<Paged>,
    pages_rx: mpsc::UnboundedReceiver<Paged>,
    status: Status,
    /// Bumped by every play that starts a song, and by every stop.
    generation: u64,
    /// Bumped by every play that makes a new queue: a queue page that comes back for an older
    /// one is dropped (the same rule as `generation`, for queues).
    queue_generation: u64,
    /// The newest queue event's revision: bumped by every `emit_queue`, 0 before the first.
    /// `QueueGet` answers with it too, so a reply and the event for the same queue match.
    queue_rev: u64,
    /// The last `queue_view`, for as long as `queue_rev` is the same.
    view_cache: Option<QueueView>,
    /// The running resolve, aborted when a newer play replaces it.
    resolving: Option<AbortHandle>,
    /// The play's queue request, and what it is for.
    loading: Option<AbortHandle>,
    pending: Option<PendingLoad>,
    /// The radio request for the end of the queue. One at a time.
    refilling: Option<AbortHandle>,
    /// The queue's next page, when it came from a radio (or another endless list).
    continuation: Option<String>,
    /// YouTube has no more songs for this queue: no more radio requests until a new queue.
    exhausted: bool,
    /// `continuation` is the next page of a radio the engine started itself (once the queue's
    /// own songs ran out), not of the list the user played: its songs get `SongItem::radio`.
    continuation_radio: bool,
    /// Whether the refill on its way (`refilling`) brings radio songs: fixed when it is asked
    /// for, since `continuation` may change before it lands.
    refill_radio: bool,
    /// The queue ran out while more songs were on the way: the next one plays when they come.
    waiting: bool,
    /// Stopped because the queue ran out (not by an error).
    at_end: bool,
    /// Songs that failed in a row; `MAX_FAILS_IN_A_ROW` of them, or a whole queue's worth,
    /// stops the skipping.
    skip_streak: usize,
    /// How long that queue was when the run of failures began (once its list was all there):
    /// the pass the run stops after. Fixed then, because radio refills grow the queue while
    /// it skips, and an endless radio of unplayable songs would never reach its length.
    skip_cap: Option<usize>,
    /// Where the current song stopped after a failure: a play goes on from there.
    resume_from: Option<f64>,
    /// The current song's details from its link (fills gaps in the queue item's).
    resolved_meta: Option<TrackMeta>,
    /// The latest link prefetch, by queue id.
    prefetch: Option<(u64, AbortHandle)>,
    /// The current song's download: repeat one (or the same song twice in a row) preloads a
    /// second reader over its bytes instead of downloading it again.
    current: Option<Source>,
    preload: Option<Preload>,
    /// Bumped by every preload resolve: an answer for an older one is dropped.
    preload_generation: u64,
    preloads_tx: mpsc::UnboundedSender<Preresolved>,
    preloads_rx: mpsc::UnboundedReceiver<Preresolved>,
    /// Where the current song starts: the play's start, moved by a seek while resolving.
    start_seconds: f64,
    /// The current song was handed to the audio thread and has not ended or failed.
    loaded: bool,
    /// The audio thread has said `Started` for the current song.
    started: bool,
    /// The current play already started its song again after an output restart. Once per
    /// play: an output that keeps dying under the song must not loop for ever.
    replayed: bool,
    /// Loads handed to the audio thread, and `Loading` events back from it.
    loads_sent: u64,
    loads_seen: u64,
    /// The position clock: only exists while playing, so a paused or stopped engine has no
    /// timer waking it.
    ticker: Option<Interval>,
    /// Saves the state (`crate::state`); `None` when nothing is saved (most tests).
    writer: Option<Writer>,
    /// The writer's word on whether saves are failing (`Writer::health`).
    save_health: Option<Arc<state::SaveHealth>>,
    /// The clients were told that saves fail; not told again until a save works and fails
    /// again, so a full disk is one notice, not one per command.
    save_error_told: bool,
    /// Something worth saving changed (a song, the queue, a pause, a seek, the volume). Saved
    /// once the command or event at hand is handled, so a burst of changes is one snapshot.
    dirty: bool,
    /// When a change that can wait (volume, mute, seek, shuffle, repeat) is saved, if nothing
    /// else saves first (`SAVE_DEBOUNCE` after the last such change). Any save clears it: the
    /// snapshot holds those changes too.
    save_at: Option<Instant>,
    /// Position ticks since the last save; `SAVE_EVERY_TICKS` of them save again. The ticker
    /// only runs while playing, so this 30 s timer only exists then too.
    ticks_since_save: u32,
    /// The current song is shown paused but was never loaded (a saved state, or the next song
    /// held after a failure while paused, see `hold`): a play loads it at `status.position`.
    restored: bool,
    /// A seek's target, for the status and the save it causes: the audio thread takes the seek
    /// a moment later, so until then its position is still the old one (a paused song would be
    /// saved at its old second, and stay so until the next save). Cleared by the next tick, the
    /// next save and the next song.
    seeked_to: Option<f64>,
    /// The playlist the queue came from (saved with the queue).
    source_playlist: Option<String>,
    /// Starts play reports; `None` when nothing is reported (most tests).
    reporter: Option<Reporter>,
    /// The report of the song playing now: from when it was first heard until it stops.
    report: Option<PlayReport>,
    /// Commands taken that pick what plays (see `EngineCmd::PlayEpoch`).
    play_epoch: u64,
    /// Like statuses learned (queue answers, lookups, likes).
    likes: Likes,
    /// Bumped whenever the song shown changes: a lookup's answer for an older one is dropped.
    liked_generation: u64,
    /// The song shown already had its one lookup (or needs none): at most one request per
    /// song start (ruling P1).
    liked_asked: bool,
    /// The running lookup, aborted when the song changes.
    liked_lookup: Option<AbortHandle>,
    /// Numbers each like sent, so its answer can be told from a later one's.
    like_seq: u64,
    /// By video id, the newest like sent for the song while any is on its way: only that
    /// one's answer is taken, so the user's last request wins, not the last answer to come
    /// back. Removed when it lands.
    likes_sent: HashMap<String, u64>,
    /// The likes on their way, by number, aborted at quit.
    like_tasks: HashMap<u64, AbortHandle>,
    /// `LyricsSong` asks waiting for the current song's details (see `answer_lyrics_waits`).
    lyrics_waits: Vec<(String, oneshot::Sender<Option<crate::lyrics::SongFacts>>)>,
    like_news_tx: mpsc::UnboundedSender<LikeNews>,
    like_news_rx: mpsc::UnboundedReceiver<LikeNews>,
    /// The sleep timer (`sleep.rs`). `None` costs nothing: no timer is waiting on it.
    sleep: Option<sleep::SleepTimer>,
    /// How long the fade before sleep lasts. `sleep::FADE`; tests shorten it.
    sleep_fade: Duration,
    /// What the last `QueueClear` took out, for `QueueUndo` (`clear.rs`).
    cleared: Option<clear::Cleared>,
    /// After a clear, no radio is fetched for the emptied queue until the song is nearly over
    /// (`clear.rs`), so the queue stays empty instead of filling at once.
    refill_hold: bool,
}

impl Engine {
    pub fn new(
        resolver: Arc<dyn Resolver>,
        source: Arc<dyn QueueSource>,
        player: AudioPlayer,
    ) -> (
        Engine,
        mpsc::Sender<EngineCmd>,
        broadcast::Sender<EngineEvent>,
    ) {
        Self::with_starter(resolver, source, player, Box::new(TrackBuffer::start))
    }

    fn with_starter(
        resolver: Arc<dyn Resolver>,
        source: Arc<dyn QueueSource>,
        player: AudioPlayer,
        start_buffer: Starter,
    ) -> (
        Engine,
        mpsc::Sender<EngineCmd>,
        broadcast::Sender<EngineEvent>,
    ) {
        let (cmd_tx, commands) = mpsc::channel(COMMANDS_CAPACITY);
        let (events, _) = broadcast::channel(EVENTS_CAPACITY);
        let (resolved_tx, resolved_rx) = mpsc::unbounded_channel();
        let (pages_tx, pages_rx) = mpsc::unbounded_channel();
        let (preloads_tx, preloads_rx) = mpsc::unbounded_channel();
        let (like_news_tx, like_news_rx) = mpsc::unbounded_channel();
        let engine = Engine {
            resolver,
            source,
            queue: Queue::new(),
            player,
            start_buffer,
            commands,
            events: events.clone(),
            resolved_tx,
            resolved_rx,
            pages_tx,
            pages_rx,
            status: Status {
                state: PlayState::Stopped,
                video_id: None,
                meta: None,
                album: None,
                album_id: String::new(),
                queue_id: None,
                position: 0.0,
                volume: 1.0,
                muted: false,
                shuffle: false,
                repeat: Repeat::Off,
                liked: None,
                sleep: None,
            },
            sleep: None,
            sleep_fade: sleep::FADE,
            cleared: None,
            refill_hold: false,
            generation: 0,
            queue_generation: 0,
            queue_rev: 0,
            view_cache: None,
            resolving: None,
            loading: None,
            pending: None,
            refilling: None,
            continuation: None,
            exhausted: false,
            continuation_radio: false,
            refill_radio: false,
            waiting: false,
            at_end: false,
            skip_streak: 0,
            skip_cap: None,
            resume_from: None,
            resolved_meta: None,
            prefetch: None,
            current: None,
            preload: None,
            preload_generation: 0,
            preloads_tx,
            preloads_rx,
            start_seconds: 0.0,
            loaded: false,
            started: false,
            replayed: false,
            loads_sent: 0,
            loads_seen: 0,
            ticker: None,
            writer: None,
            save_health: None,
            save_error_told: false,
            dirty: false,
            save_at: None,
            ticks_since_save: 0,
            restored: false,
            seeked_to: None,
            source_playlist: None,
            reporter: None,
            report: None,
            play_epoch: 0,
            likes: Likes::default(),
            liked_generation: 0,
            liked_asked: false,
            liked_lookup: None,
            like_seq: 0,
            likes_sent: HashMap::new(),
            like_tasks: HashMap::new(),
            lyrics_waits: Vec::new(),
            like_news_tx,
            like_news_rx,
        };
        (engine, cmd_tx, events)
    }

    /// Takes up a saved state (before `run`): the queue, the current song paused at its
    /// second, volume, shuffle, repeat and the queue's source. Nothing is fetched or
    /// downloaded until a play.
    pub fn restore(&mut self, saved: Saved) {
        let current = (!saved.queue.is_empty()).then_some(saved.current_index);
        // Shuffle on with no order saved: `Queue::restore` falls back to the play order.
        let original = saved
            .shuffle
            .then(|| saved.original_order.unwrap_or_default());
        self.queue = Queue::restore(saved.queue, current, original, saved.repeat);
        self.source_playlist = saved.source_playlist;
        self.continuation = saved.continuation;
        self.exhausted = saved.exhausted;
        self.continuation_radio = saved.continuation_radio;
        let volume = if saved.volume.is_finite() {
            saved.volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        // Muted stays muted: silent, with its volume kept for unmuting.
        self.player
            .set_volume(if saved.muted { 0.0 } else { volume });
        self.status.volume = volume;
        self.status.muted = saved.muted;
        self.status.shuffle = self.queue.shuffle();
        self.status.repeat = self.queue.repeat();
        let Some(item) = self.queue.current().cloned() else {
            return;
        };
        let at = if saved.position.is_finite() {
            saved.position.max(0.0)
        } else {
            0.0
        };
        // Paused, never Playing: a restart (an update, an idle quit) must not start music by
        // itself.
        self.hold(&item, at);
    }

    /// Shows `item`, already the queue's current item, paused at `at` without loading it: a
    /// play (`resume`) fetches its link and download then, from `status.position`. Sends no
    /// events.
    fn hold(&mut self, item: &QueueItem, at: f64) {
        // A seek's target belongs to the song before; left set, the next save would write it
        // as this song's second.
        self.seeked_to = None;
        self.status.video_id = Some(item.song.video_id.clone());
        self.reset_liked();
        self.status.queue_id = Some(item.id);
        self.status.album = item.song.album.clone();
        self.status.album_id = item.song.album_id.clone();
        self.status.meta = song_meta(&item.song, None);
        self.status.position = at;
        self.start_seconds = at;
        self.status.state = PlayState::Paused;
        self.restored = true;
    }

    /// Saves the state through `writer` from now on, and once more on the way out.
    pub fn save_with(&mut self, writer: Writer) {
        self.save_health = Some(writer.health());
        self.writer = Some(writer);
    }

    /// Reports every song heard from now on to the account's history.
    pub fn report_with(&mut self, reporter: Reporter) {
        self.reporter = Some(reporter);
    }

    /// Downloads tracks with links on `base`'s origin (a local http test server) allowed as
    /// well as the allowlist. For tests only, like `TrackBuffer::start_with_test_base`: it is
    /// the one way past the https allowlist for an engine's downloads (ruling R7).
    pub fn download_from_test_base(&mut self, base: Url) {
        // No timeouts, as in the engine's own tests: a paused test clock would fire them.
        let client = reqwest::Client::new();
        self.start_buffer = Box::new(move |stream, relink| {
            TrackBuffer::start_with_test_base(stream, relink, base.clone(), client.clone())
        });
    }

    /// Runs until `Quit`, or until every command sender is gone. Stops the audio thread on
    /// the way out.
    pub async fn run(mut self) {
        let (mut audio, forwarder) = forward_audio_events(&self.player);
        loop {
            // Worked out before the wait (it reads the player), and again each turn, so a
            // seek or a pause moves it.
            let sleep_at = self.sleep_wake();
            tokio::select! {
                cmd = self.commands.recv() => match cmd {
                    None | Some(EngineCmd::Quit) => break,
                    Some(cmd) => self.handle(cmd),
                },
                Some(r) = self.resolved_rx.recv() => self.on_resolved(r),
                Some(p) = self.pages_rx.recv() => self.on_page(p),
                Some(p) = self.preloads_rx.recv() => self.on_preloaded(p),
                Some(n) = self.like_news_rx.recv() => self.on_like_news(n),
                Some(e) = audio.recv() => self.on_audio(e),
                () = next_tick(&mut self.ticker) => self.on_tick(),
                // A burst of volume, seek, mute, shuffle or repeat changes has settled.
                () = save_due(self.save_at) => self.dirty = true,
                // The sleep timer's next step: never, while none is set.
                () = save_due(sleep_at) => self.on_sleep(),
                () = save_failed(&self.save_health) => self.on_save_failed(),
            }
            if self.dirty {
                self.write_state();
            }
            if !self.lyrics_waits.is_empty() {
                self.answer_lyrics_waits();
            }
        }
        // Every way out (the socket's quit, idle, a signal) ends here: one last save, while
        // the player still knows the position. Bounded, so a hung disk can't hold up a stop.
        // The song playing now gets its last report (best-effort: the runtime may stop
        // before it is sent).
        let at = if self.loaded && self.started {
            self.played_to()
        } else {
            self.snapshot().position
        };
        self.end_report(at);
        if let Some(writer) = self.writer.take() {
            let last = self.saved();
            if !writer.finish(last, LAST_SAVE_WAIT).await {
                eprintln!("ytmfast: the play state was not saved in time; quitting anyway");
            }
        }
        let prefetch = self.prefetch.take().map(|(_, task)| task);
        self.drop_preload();
        for task in [
            self.resolving.take(),
            self.loading.take(),
            self.refilling.take(),
            self.liked_lookup.take(),
            prefetch,
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
        }
        // A like still on its way is not left talking to YouTube after the engine is gone;
        // its asker hears that no answer is coming.
        for (_, task) in self.like_tasks.drain() {
            task.abort();
        }
        // Dropping the player cancels its reader and joins the audio thread; the forwarder
        // ends when that thread's event sender goes with it. Both are joins, so off this
        // runtime's threads: the audio thread may be finishing a write into the sink.
        let player = self.player;
        let _ = tokio::task::spawn_blocking(move || {
            drop(player);
            if let Some(f) = forwarder {
                let _ = f.join();
            }
        })
        .await;
    }

    fn handle(&mut self, cmd: EngineCmd) {
        // A `play` with no id and a Toggle pick what plays only from Stopped, where they start
        // something; with a song loaded they pause or resume it, and a `playPage` on its way
        // should still play after that (rulings P7, P9).
        let stopped = self.status.state == PlayState::Stopped;
        let picks = match &cmd {
            EngineCmd::Play {
                video_id,
                playlist_id,
                ..
            } => video_id.is_some() || playlist_id.is_some() || stopped,
            EngineCmd::Toggle => stopped,
            EngineCmd::QueueJump(_) | EngineCmd::Next | EngineCmd::Previous => true,
            // These two change what plays as `Next` does: a seek at or past the end plays the
            // next song, and removing the current song plays the one taking its place (or stops).
            EngineCmd::Seek(seconds) => self.seek_ends_song(*seconds),
            EngineCmd::QueueRemove(id) => self.queue.current().is_some_and(|i| i.id == *id),
            _ => false,
        };
        if picks {
            self.play_epoch += 1;
        }
        match cmd {
            EngineCmd::Play {
                video_id,
                playlist_id,
                index,
                params,
                start_seconds,
            } => self.play(video_id, playlist_id, index, params, start_seconds),
            EngineCmd::Pause => self.pause(),
            EngineCmd::Toggle => match self.status.state {
                PlayState::Playing | PlayState::Buffering => self.pause(),
                PlayState::Paused => self.resume(),
                PlayState::Stopped => self.play(None, None, None, None, 0.0),
            },
            EngineCmd::Seek(seconds) => self.seek(seconds),
            EngineCmd::Volume(v) => self.volume(v),
            EngineCmd::Status(reply) => {
                let _ = reply.send(self.snapshot());
            }
            EngineCmd::Next => self.advance(false, false),
            EngineCmd::Previous => self.previous(),
            EngineCmd::QueueGet(reply) => {
                let _ = reply.send(self.queue_view());
            }
            EngineCmd::QueueAdd { songs, at, added } => {
                let ok = self.queue_add(songs, at);
                let _ = added.send(ok);
            }
            EngineCmd::QueueRemove(id) => self.queue_remove(id),
            EngineCmd::QueueJump(id) => self.queue_jump(id),
            EngineCmd::QueueMove { id, index } => {
                if self.queue.move_to(id, index) {
                    self.emit_queue();
                } else {
                    self.not_in_queue();
                }
            }
            EngineCmd::Shuffle(on) => {
                self.queue.set_shuffle(on);
                self.emit_queue_soon();
                self.emit_state_unsaved();
            }
            EngineCmd::Repeat(repeat) => {
                self.queue.set_repeat(repeat);
                self.emit_queue_soon();
                self.emit_state_unsaved();
                // Repeat off can leave the queue short of songs.
                self.maybe_refill();
            }
            EngineCmd::PlayEpoch(reply) => {
                let _ = reply.send(self.play_epoch);
            }
            EngineCmd::PlayIfLatest {
                epoch,
                play,
                played,
            } => {
                let latest = epoch == self.play_epoch && matches!(*play, EngineCmd::Play { .. });
                let _ = played.send(latest);
                if latest {
                    // Through `handle` again, so it counts as a play itself.
                    return self.handle(*play);
                }
            }
            EngineCmd::Like {
                video_id,
                status,
                reply,
            } => self.like(video_id, status, reply),
            EngineCmd::Mute(on) => self.mute(on),
            EngineCmd::QueueClear { reply } => {
                let _ = reply.send(self.queue_clear());
            }
            EngineCmd::QueueUndo { reply } => {
                let _ = reply.send(self.queue_undo());
            }
            EngineCmd::Sleep(set) => self.sleep_set(set),
            // Neither changes what plays: no preload check below.
            EngineCmd::LyricsTab { video_id, reply } => {
                let _ = reply.send(self.likes.tab(&video_id));
                return;
            }
            EngineCmd::LyricsSong {
                video_id,
                wait,
                reply,
            } => {
                match self.lyrics_song(&video_id) {
                    None if wait && self.status.video_id.as_deref() == Some(&video_id) => {
                        self.lyrics_waits.push((video_id, reply));
                    }
                    facts => {
                        let _ = reply.send(facts);
                    }
                }
                return;
            }
            EngineCmd::LearnSong { video_id, next } => {
                self.likes.learn_tab(&video_id, next.lyrics_tab);
                if let Some(status) = next.like {
                    self.learn_like(&video_id, status);
                }
                return;
            }
            // Handled by `run`.
            EngineCmd::Quit => {}
        }
        // Whatever changed the next item (a skip, a jump, a removal, a move, shuffle, repeat,
        // a new play) changed what follows the current song.
        self.check_preload();
    }

    fn play(
        &mut self,
        video_id: Option<String>,
        playlist_id: Option<String>,
        index: Option<usize>,
        params: Option<String>,
        start_seconds: f64,
    ) {
        let start = if start_seconds.is_finite() {
            start_seconds.max(0.0)
        } else {
            0.0
        };
        let request = match (&video_id, &playlist_id) {
            (None, None) => return self.play_current(start),
            // A song's radio is asked for with its seed song.
            (Some(v), Some(p)) if p.starts_with(RADIO_PREFIX) => NextRequest {
                video_id: Some(v.clone()),
                playlist_id: Some(p.clone()),
                params,
                ..NextRequest::default()
            },
            // An album or playlist by its id alone: with a video id too, YouTube answers
            // with just that song (tests/fixtures/NEXT_FIXTURES.md).
            (_, Some(p)) => NextRequest {
                playlist_id: Some(p.clone()),
                params,
                ..NextRequest::default()
            },
            // A lone song: its radio fills the queue behind it, so "radio when the queue
            // runs out" holds from the first song.
            (Some(v), None) => NextRequest {
                video_id: Some(v.clone()),
                playlist_id: Some(format!("{RADIO_PREFIX}{v}")),
                params,
                ..NextRequest::default()
            },
        };
        self.new_queue();
        self.source_playlist = request.playlist_id.clone();
        match &video_id {
            Some(id) => {
                // It plays at once, without waiting for the list.
                self.queue.replace(vec![bare_song(id)], 0);
                self.emit_queue();
                self.start_current(start);
            }
            None => {
                self.queue.replace(Vec::new(), 0);
                self.emit_queue();
                self.halt();
                self.show_nothing();
                self.status.position = start;
                self.status.state = PlayState::Buffering;
                self.emit_state();
            }
        }
        self.pending = Some(PendingLoad {
            seed: video_id,
            index,
            start,
            report_errors: playlist_id.is_some(),
            added: HashMap::new(),
            like_for: request.video_id.clone(),
        });
        self.loading = Some(self.request(request, false));
    }

    /// A play without an id or a playlist.
    fn play_current(&mut self, start: f64) {
        match self.status.state {
            PlayState::Paused => {
                if start > 0.0 {
                    self.seek(start);
                }
                self.resume();
            }
            PlayState::Playing | PlayState::Buffering => {
                if start > 0.0 {
                    self.seek(start);
                }
            }
            PlayState::Stopped => {
                // The queue ran out and songs were added since, or songs were added to a queue
                // with nothing current yet: go on with them. Liked songs (below) only when the
                // queue is truly empty, so a play never throws away songs the user queued.
                if (self.at_end || self.queue.current().is_none())
                    && self.queue.peek_next(false).is_some()
                {
                    return self.advance(false, false);
                }
                if self.queue.current().is_some() {
                    let from = if start > 0.0 {
                        start
                    } else {
                        self.resume_from.unwrap_or(0.0)
                    };
                    self.start_current(from);
                } else {
                    self.play(None, Some(LIKED_SONGS.into()), None, None, start);
                }
            }
        }
    }

    /// Forgets everything about the old queue's fetching: its answers are dropped when they
    /// come.
    fn new_queue(&mut self) {
        self.queue_generation += 1;
        self.drop_preload();
        let prefetch = self.prefetch.take().map(|(_, task)| task);
        for task in [self.loading.take(), self.refilling.take(), prefetch]
            .into_iter()
            .flatten()
        {
            task.abort();
        }
        self.pending = None;
        self.continuation = None;
        self.exhausted = false;
        self.continuation_radio = false;
        // A new queue is a fresh start: nothing held back from a clear, nothing to undo.
        self.refill_hold = false;
        self.cleared = None;
        self.waiting = false;
        self.at_end = false;
        self.skip_streak = 0;
        self.skip_cap = None;
        self.resume_from = None;
    }

    /// Asks the queue source for a page, tagged with the current queue.
    fn request(&self, req: NextRequest, refill: bool) -> AbortHandle {
        let source = self.source.clone();
        let tx = self.pages_tx.clone();
        let queue_generation = self.queue_generation;
        let task = tokio::spawn(async move {
            let video_id = req.video_id.clone();
            let result = source.next(req).await;
            let _ = tx.send(Paged {
                queue_generation,
                refill,
                video_id,
                result,
            });
        });
        task.abort_handle()
    }

    fn on_page(&mut self, p: Paged) {
        if p.queue_generation != self.queue_generation {
            return;
        }
        // The song the request named: its like status and Lyrics tab came with the queue
        // (ruling P1; the tab for lyrics, Task 6).
        if let (Some(id), Ok(page)) = (&p.video_id, &p.result) {
            self.likes.learn_tab(id, page.lyrics_tab.clone());
            if let Some(s) = page.like {
                self.learn_like(id, s);
            }
        }
        if p.refill {
            self.refilling = None;
            self.on_refill(p.result);
        } else {
            self.loading = None;
            self.on_load(p.result);
        }
        self.check_preload();
        // A song that started while its queue was on the way waited for the queue's answer
        // to know its like status; without one there, it asks now.
        if self.loaded && self.started {
            self.want_liked();
        }
    }

    /// A play's queue arrived (or failed).
    fn on_load(&mut self, result: Result<NextPage, Error>) {
        let Some(plan) = self.pending.take() else {
            return;
        };
        let result = result.and_then(|page| {
            if page.items.is_empty() {
                Err(Error::Unavailable("YouTube sent no queue".into()))
            } else {
                Ok(page)
            }
        });
        let page = match result {
            Ok(page) => page,
            Err(e) => {
                let unavailable = matches!(e, Error::Unavailable(_));
                if plan.report_errors || plan.seed.is_none() {
                    self.emit(EngineEvent::Error {
                        code: e.code(),
                        message: e.to_string(),
                    });
                } else if !unavailable {
                    // The code only: the radio is a background extra, and the song plays on.
                    eprintln!("ytmfast: could not fetch the song's radio ({})", e.code());
                }
                // "No queue" means no songs to come; anything else may work on a later try.
                if unavailable {
                    self.exhausted = true;
                }
                // With no seed, nothing played until the list came, unless the user added a
                // song and skipped to it: that one plays on (a step 2 parked item), and only
                // an engine with nothing current stops.
                if plan.seed.is_none() && self.queue.current().is_none() {
                    self.status.state = PlayState::Stopped;
                    self.emit_state();
                } else if self.waiting {
                    // Not another request at once: a source that keeps failing would loop.
                    self.stop_at_end();
                }
                return;
            }
        };
        self.continuation = page.continuation;
        let kept = self.kept(&plan.added);
        // The songs the user added go back in after the list (they were asked for, and each
        // add was checked against the cap), so the list gets only the room they leave: the
        // queue never passes `MAX_ITEMS` (ruling S15; a step 2 parked item).
        let room = crate::queue::MAX_ITEMS
            .saturating_sub(kept.played.len() + kept.next.len() + kept.end.len());
        // The user is already on a song they added (skipped or jumped to it) while the list
        // was coming: it stays current, with its queue id, and the list fits around it.
        let playing_kept = kept.played.last().map(|i| i.id);
        match plan.seed {
            None => {
                match plan.index {
                    Some(i) => self.queue.replace_within(page.items, i, room),
                    // Shuffled, a random song starts (`Queue::replace_unpicked`).
                    None => self.queue.replace_unpicked(page.items, room),
                };
                let start_id = self.queue.current().map(|i| i.id);
                if let Some(now) = playing_kept {
                    // What the user heard is put back and stays current, also when the list
                    // got no room at all (the user filled the queue while it loaded: no start
                    // song, an empty queue to put it back into).
                    self.queue.insert_items(kept.played, AddAt::Next);
                    self.queue.jump(now);
                    // The list's start song comes next: it was never heard. (While shuffled
                    // this moves it in the play order only, like any move.) `move_to` takes
                    // the index after the start song is taken out: it sits before the current
                    // song (the played ones went in right after it), so the current song's
                    // index is the place right after it.
                    if let Some(start) = start_id {
                        let c = self.queue.current_index().unwrap_or(0);
                        let s = self.queue.items().iter().position(|i| i.id == start);
                        let to = if s.is_some_and(|s| s < c) { c } else { c + 1 };
                        self.queue.move_to(start, to);
                    }
                }
                self.queue.insert_items(kept.next, AddAt::Next);
                self.queue.insert_items(kept.end, AddAt::End);
                // A list with no room left and no added song playing has no start song: the
                // first song added plays, from its start (the play's second was for the
                // list's song), rather than nothing at all.
                let mut start = plan.start;
                if self.queue.current().is_none()
                    && let Some(first) = self.queue.items().first().map(|i| i.id)
                {
                    self.queue.jump(first);
                    start = 0.0;
                }
                self.emit_queue();
                if playing_kept.is_some() {
                    self.emit_state();
                    if self.waiting {
                        // The added song already ended or failed while the list was coming.
                        self.waiting = false;
                        return self.advance(false, true);
                    }
                } else {
                    let paused = self.status.state == PlayState::Paused;
                    self.start_current(start);
                    if paused {
                        self.pause();
                    }
                }
            }
            Some(seed) => {
                // The seed already plays: find it in the list (at the play's index if it is
                // there), so its item there becomes current; a list without it gets it first.
                let mut songs = page.items;
                let at = plan
                    .index
                    .filter(|&i| songs.get(i).is_some_and(|s| s.video_id == seed))
                    .or_else(|| songs.iter().position(|s| s.video_id == seed));
                let at = at.unwrap_or_else(|| {
                    songs.insert(0, bare_song(&seed));
                    0
                });
                self.queue.replace_within(songs, at, room);
                if let Some(now) = playing_kept {
                    // The seed was heard, then what the user added: they follow it.
                    self.queue.insert_items(kept.played, AddAt::Next);
                    self.queue.jump(now);
                }
                self.queue.insert_items(kept.next, AddAt::Next);
                self.queue.insert_items(kept.end, AddAt::End);
                // With an added song current, the status already shows it (its id is kept).
                if playing_kept.is_none()
                    && let Some(item) = self.queue.current()
                {
                    self.status.queue_id = Some(item.id);
                    self.status.album = item.song.album.clone();
                    self.status.album_id = item.song.album_id.clone();
                }
                self.refresh_meta();
                self.emit_queue();
                self.emit_state();
                if self.waiting {
                    // The seed already ended or failed while the list was coming.
                    self.waiting = false;
                    return self.advance(false, true);
                }
            }
        }
        self.maybe_refill();
    }

    /// The songs in `added` still in the queue, sorted for putting back once the list lands:
    /// as if they were added after it. When the current item is one of them, it and the ones
    /// before it are `played`; the rest go by how they were added.
    fn kept(&self, added: &HashMap<u64, AddAt>) -> Kept {
        let mut kept = Kept::default();
        if added.is_empty() {
            return kept;
        }
        let current = self
            .queue
            .current()
            .filter(|i| added.contains_key(&i.id))
            .and(self.queue.current_index());
        for (p, item) in self.queue.items().iter().enumerate() {
            let Some(at) = added.get(&item.id) else {
                continue;
            };
            let to = match (current, at) {
                (Some(c), _) if p <= c => &mut kept.played,
                (_, AddAt::Next) => &mut kept.next,
                (_, AddAt::End) => &mut kept.end,
            };
            to.push(item.clone());
        }
        kept
    }

    /// More radio songs for the end of the queue arrived (or failed).
    fn on_refill(&mut self, result: Result<NextPage, Error>) {
        match result {
            Ok(mut page) => {
                self.continuation = page.continuation;
                // The page's next page is the same source's: the engine's radio stays radio.
                self.continuation_radio = self.refill_radio;
                for song in &mut page.items {
                    song.radio = self.refill_radio;
                }
                let added = self.queue.append_radio(page.items);
                if added == 0 {
                    // Nothing new (radio pages overlap): asking again could loop.
                    self.exhausted = true;
                } else {
                    self.emit_queue();
                }
                if self.waiting {
                    self.waiting = false;
                    if added > 0 {
                        self.advance(false, true);
                    } else {
                        self.stop_at_end();
                    }
                } else if added > 0 {
                    self.maybe_refill();
                }
            }
            Err(e) => {
                let unavailable = matches!(e, Error::Unavailable(_));
                if unavailable {
                    // "YouTube sent no queue": no more songs (ruling S7).
                    self.exhausted = true;
                } else {
                    eprintln!("ytmfast: could not fetch more radio songs ({})", e.code());
                }
                if self.waiting {
                    if !unavailable {
                        self.emit(EngineEvent::Error {
                            code: e.code(),
                            message: e.to_string(),
                        });
                    }
                    self.stop_at_end();
                }
            }
        }
    }

    /// Fetches more radio songs when the queue is about to run out: the radio's next page if
    /// the queue came from one, else the radio of the queue's last song. Never while a request
    /// is out, and never again once YouTube had no more.
    fn maybe_refill(&mut self) {
        if self.loading.is_some()
            || self.refilling.is_some()
            || self.refill_hold
            || self.exhausted
            || !self.queue.needs_more()
        {
            return;
        }
        let Some(last) = self.queue.items().last() else {
            return;
        };
        // The list's own next page brings its own songs; the radio of the last song (or that
        // radio's next page) brings radio songs, which the widget shows after its "Autoplay"
        // divider, as YouTube Music shows its autoplay picks after the queue.
        self.refill_radio = self.continuation.is_none() || self.continuation_radio;
        let req = match &self.continuation {
            Some(c) => NextRequest {
                continuation: Some(c.clone()),
                ..NextRequest::default()
            },
            None => {
                let id = last.song.video_id.clone();
                NextRequest {
                    playlist_id: Some(format!("{RADIO_PREFIX}{id}")),
                    video_id: Some(id),
                    ..NextRequest::default()
                }
            }
        };
        self.refilling = Some(self.request(req, true));
    }

    /// Moves on to the next item: `auto` when the song ended by itself (only then does repeat
    /// one play it again). At the end of the queue it waits for songs on the way, or stops.
    fn advance(&mut self, auto: bool, keep_pause: bool) {
        // Moving on with nothing queued asks for the radio (a clear held it back).
        self.refill_hold = false;
        let paused = keep_pause && self.status.state == PlayState::Paused;
        if self.queue.next(auto).is_some() {
            self.start_current(0.0);
            if paused {
                self.pause();
            }
            self.emit_queue();
            self.maybe_refill();
            return;
        }
        self.maybe_refill();
        if self.loading.is_some() || self.refilling.is_some() {
            self.halt();
            self.waiting = true;
            if !paused {
                self.status.state = PlayState::Buffering;
            }
            self.emit_state();
        } else {
            self.stop_at_end();
        }
    }

    fn stop_at_end(&mut self) {
        self.halt();
        self.waiting = false;
        self.at_end = true;
        self.status.state = PlayState::Stopped;
        self.emit_state();
    }

    /// Stops what plays (keeping its position in the status) and drops its resolve.
    fn halt(&mut self) {
        let mut ended_at = self.status.position;
        if self.loaded && self.started {
            self.status.position = self.player.position();
            ended_at = self.played_to();
        }
        self.end_report(ended_at);
        self.generation += 1;
        if let Some(task) = self.resolving.take() {
            task.abort();
        }
        self.drop_preload();
        self.current = None;
        self.player.stop();
        self.loaded = false;
        self.started = false;
        self.ticker = None;
        self.restored = false;
    }

    fn previous(&mut self) {
        let position = self.snapshot().position;
        let moved = matches!(self.queue.previous(position), Previous::Item(_));
        if moved {
            self.start_current(0.0);
            self.emit_queue();
            self.maybe_refill();
        } else if self.loaded || self.restored {
            // A paused song goes back to its start and stays paused.
            self.seek(0.0);
        } else if self.queue.current().is_some() {
            self.start_current(0.0);
        }
    }

    /// False when the queue is full (nothing changed).
    fn queue_add(&mut self, songs: Vec<SongItem>, at: AddAt) -> bool {
        let first = self.queue.next_id();
        if !self.queue.add(songs, at) {
            return false;
        }
        // A play's list still on its way replaces the queue when it lands: these are put
        // back then.
        if let Some(plan) = &mut self.pending {
            plan.added
                .extend((first..self.queue.next_id()).map(|id| (id, at)));
        }
        self.emit_queue();
        // The user queued something after a clear: the queue is theirs again, and the radio
        // follows it as it follows any queue.
        self.refill_hold = false;
        if self.waiting {
            self.waiting = false;
            self.advance(false, true);
        } else {
            self.maybe_refill();
        }
        true
    }

    fn queue_remove(&mut self, id: u64) {
        let was_current = self.queue.current().map(|i| i.id) == Some(id);
        if !self.queue.remove(id) {
            return self.not_in_queue();
        }
        if was_current {
            if self.queue.current().is_some() {
                // The queue's new current item takes the removed song's place, in its state.
                match self.status.state {
                    PlayState::Stopped => self.show_current(),
                    PlayState::Paused => {
                        self.start_current(0.0);
                        self.pause();
                    }
                    PlayState::Playing | PlayState::Buffering => self.start_current(0.0),
                }
            } else {
                self.halt();
                self.waiting = false;
                self.at_end = false;
                self.show_nothing();
                self.status.position = 0.0;
                self.status.state = PlayState::Stopped;
                self.emit_state();
            }
        }
        self.emit_queue();
        self.maybe_refill();
    }

    fn queue_jump(&mut self, id: u64) {
        if self.queue.jump(id).is_none() {
            return self.not_in_queue();
        }
        self.start_current(0.0);
        self.emit_queue();
        self.maybe_refill();
    }

    /// A queue id the queue doesn't have (a widget acting on an old copy of the queue).
    fn not_in_queue(&self) {
        let e = Error::Unavailable("not in the queue".into());
        self.emit(EngineEvent::Error {
            code: e.code(),
            message: e.to_string(),
        });
    }

    /// The status shows the queue's current item without playing it.
    fn show_current(&mut self) {
        let Some(item) = self.queue.current().cloned() else {
            return;
        };
        self.resolved_meta = None;
        self.status.video_id = Some(item.song.video_id.clone());
        self.reset_liked();
        self.status.queue_id = Some(item.id);
        self.status.album = item.song.album.clone();
        self.status.album_id = item.song.album_id.clone();
        self.status.meta = song_meta(&item.song, None);
        self.status.position = 0.0;
        self.resume_from = None;
        self.emit_state();
    }

    fn show_nothing(&mut self) {
        self.resolved_meta = None;
        self.status.video_id = None;
        self.reset_liked();
        self.status.queue_id = None;
        self.status.album = None;
        self.status.album_id.clear();
        self.status.meta = None;
    }

    /// Plays the queue's current item from `start`.
    fn start_current(&mut self, start: f64) {
        let Some(item) = self.queue.current().cloned() else {
            return;
        };
        // A skip or a new play moves "end of the song" on to this song.
        self.sleep_song_changed();
        self.waiting = false;
        self.at_end = false;
        self.resume_from = None;
        self.resolved_meta = None;
        self.status.queue_id = Some(item.id);
        self.status.album = item.song.album.clone();
        self.status.album_id = item.song.album_id.clone();
        // The queue item's details show at once; the link's only fill its gaps.
        self.status.meta = song_meta(&item.song, None);
        // The old song's report ends now, while the preload still tells whether the audio
        // thread already moved on to it (`played_to`); `begin` would see it taken.
        if self.loaded && self.started {
            let at = self.played_to();
            self.end_report(at);
        }
        // Skipped (or jumped) to the preloaded item: its link and download are here already.
        let ready = match self.preload.take() {
            Some(Preload {
                queue_id,
                state: PreloadState::Ready { source, .. },
            }) if queue_id == item.id => Some(source),
            other => {
                self.preload = other;
                None
            }
        };
        match ready {
            Some(source) => self.start_from(source, start),
            None => self.start(item.song.video_id, start),
        }
    }

    /// Drops the old song at once, and shows the new one buffering.
    fn begin(&mut self, video_id: &str, start: f64) {
        // The old song's report ends where it stopped playing.
        let was_at = if self.loaded && self.started {
            self.played_to()
        } else {
            self.status.position
        };
        self.end_report(was_at);
        self.generation += 1;
        if let Some(task) = self.resolving.take() {
            task.abort();
        }
        self.drop_preload();
        self.current = None;
        // Cancels the old track's reader too, so an audio thread stuck opening it is freed.
        self.player.stop();
        self.loaded = false;
        self.started = false;
        self.replayed = false;
        self.restored = false;
        // The old song's seek target: left set, the next save would give it to this song.
        self.seeked_to = None;
        self.ticker = None;
        self.start_seconds = start;
        self.status.state = PlayState::Buffering;
        self.status.video_id = Some(video_id.to_string());
        self.reset_liked();
        self.status.position = start;
        self.emit_state();
        crate::trace::play(video_id);
    }

    /// A song whose download is already running (its preload): no resolve, no new download.
    fn start_from(&mut self, source: Source, start: f64) {
        self.begin(&source.video_id, start);
        self.resolved_meta = Some(source.meta.clone());
        self.refresh_meta();
        self.load_source(source);
    }

    /// A new song: drop the old one at once and resolve the new one in the background.
    fn start(&mut self, video_id: String, start: f64) {
        self.begin(&video_id, start);
        let resolver = self.resolver.clone();
        let tx = self.resolved_tx.clone();
        let generation = self.generation;
        // The queue item's title and artist, when it has them: the resolve then skips the
        // oEmbed lookup (a request of its own) that would only fetch the same details.
        let known = self
            .queue
            .current()
            .filter(|i| i.song.video_id == video_id)
            .and_then(|i| known_details(&i.song));
        let task = tokio::spawn(async move {
            let result = resolver.resolve_with(&video_id, known).await;
            let _ = tx.send(Resolved { generation, result });
        });
        self.resolving = Some(task.abort_handle());
    }

    fn on_resolved(&mut self, r: Resolved) {
        if r.generation != self.generation {
            return;
        }
        self.resolving = None;
        let stream = match r.result {
            Ok(s) => s,
            Err(e) => {
                crate::trace::mark("resolve failed");
                // This song can't be played: the next one may. Anything else (signed out,
                // the network, a bug) would fail every song the same way, so it stops.
                if matches!(e, Error::Unavailable(_) | Error::StreamFailed(_)) {
                    return self.skip_unplayable(&e);
                }
                return self.fail(&e);
            }
        };
        crate::trace::mark("link resolved");
        self.resolved_meta = Some(stream.meta.clone());
        self.refresh_meta();
        let known = self.status.meta.as_ref().map_or(0, |m| m.length_seconds);
        let source = self.source(stream, known);
        self.load_source(source);
    }

    /// Starts `stream`'s download. `known` is the song's length from elsewhere (its queue
    /// item), for a link that states none.
    fn source(&self, stream: Stream, known: u32) -> Source {
        let gain = loudness_gain(stream.loudness_db);
        let mime = stream.mime.clone();
        let video_id = stream.video_id.clone();
        let meta = stream.meta.clone();
        // The link's own length first: it describes the file the audio thread decodes.
        let length_hint = [stream.meta.length_seconds, known]
            .into_iter()
            .find(|s| *s > 0)
            .map(f64::from);
        // A link that stops working mid-song is replaced by a fresh one, never a cached one
        // (ruling R2).
        let relink: Relink = {
            let resolver = self.resolver.clone();
            let id = stream.video_id.clone();
            Box::new(move || {
                let resolver = resolver.clone();
                let id = id.clone();
                Box::pin(async move { resolver.resolve_fresh(&id).await.map(|s| s.url) })
            })
        };
        Source {
            buffer: (self.start_buffer)(stream, relink),
            video_id,
            mime,
            gain,
            length_hint,
            meta,
        }
    }

    /// Hands the current song's download to the audio thread, and plays it unless paused.
    fn load_source(&mut self, source: Source) {
        self.player.load(
            source.buffer.reader(),
            &source.mime,
            source.gain,
            self.start_seconds,
            source.length_hint,
        );
        self.current = Some(source);
        self.loads_sent += 1;
        self.loaded = true;
        // Paused while it resolved: it loads paused at its start point.
        if self.status.state == PlayState::Buffering {
            self.player.play();
        }
        self.emit_state();
    }

    /// An unplayable song: report it and move on, unless `MAX_FAILS_IN_A_ROW` songs or a
    /// queue's worth (a full pass, measured when the run began) failed in a row, which stops
    /// rather than skipping on. While paused, it moves to the next song but holds it unloaded until a play.
    fn skip_unplayable(&mut self, e: &Error) {
        eprintln!(
            "{}",
            failure_log("a song could not be played, skipping it", e)
        );
        self.emit(EngineEvent::Error {
            code: e.code(),
            message: e.to_string(),
        });
        self.loaded = false;
        self.started = false;
        self.ticker = None;
        self.skip_streak += 1;
        // While a play's list is still coming, the queue isn't all there yet: the pass is
        // measured at the first failure after it came.
        if self.loading.is_none() && self.skip_cap.is_none() {
            self.skip_cap = Some(self.queue.len());
        }
        let pass_done = self
            .skip_cap
            .is_some_and(|cap| self.loading.is_none() && self.skip_streak >= cap);
        if pass_done || self.skip_streak >= MAX_FAILS_IN_A_ROW {
            self.resume_from = None;
            self.status.state = PlayState::Stopped;
            self.emit_state();
            return;
        }
        // Paused by hand while it loaded: move on, but hold the next song unloaded until a
        // play. Otherwise a run of failures walks the whole queue while nobody listens, a link
        // lookup (and its yt-dlp fallback) every few seconds (2026-11-27: every song failed
        // and a pause didn't stop it; the owner's pick: "pause stops it"). At the end of the
        // queue `advance` waits for more songs, and loads the first that comes paused, as it
        // always does: one fetch, then a failure holds the next.
        if self.status.state == PlayState::Paused {
            self.refill_hold = false;
            if let Some(item) = self.queue.next(false).cloned() {
                self.resolved_meta = None;
                self.resume_from = None;
                self.hold(&item, 0.0);
                self.emit_queue();
                self.emit_state();
                self.maybe_refill();
                return;
            }
        }
        self.advance(false, true);
    }

    /// The current song's details: its queue item's, with gaps filled from its link.
    fn refresh_meta(&mut self) {
        if let Some(item) = self.queue.current()
            && self.status.video_id.as_deref() == Some(item.song.video_id.as_str())
        {
            self.status.meta = song_meta(&item.song, self.resolved_meta.as_ref());
        }
        self.fill_bare_current();
    }

    /// Gives a bare current item (`bare_song`: a song played by id whose list didn't hold it)
    /// its link's details, so the Queue tab shows the song playing, not an empty row
    /// (2026-10-13: "Stick Season" played with shuffle on, its queue row had no title, artist
    /// or cover while the now-playing line had all three).
    fn fill_bare_current(&mut self) {
        let Some(meta) = self.resolved_meta.clone().filter(|m| !m.title.is_empty()) else {
            return;
        };
        let playing = self.status.video_id.clone();
        let Some(song) = self.queue.current_song_mut() else {
            return;
        };
        if !song.title.is_empty() || playing.as_deref() != Some(song.video_id.as_str()) {
            return;
        }
        song.title = meta.title;
        if song.artists.is_empty() && !meta.artist.is_empty() {
            song.artists = vec![meta.artist];
        }
        if song.thumbnail.is_none() {
            song.thumbnail = meta.thumbnail;
        }
        if song.length_seconds == 0 {
            song.length_seconds = meta.length_seconds;
        }
        self.emit_queue();
    }

    fn pause(&mut self) {
        match self.status.state {
            PlayState::Playing => {
                self.player.pause();
                self.status.position = self.player.position();
                if let Some(r) = &self.report {
                    r.pause(self.status.position);
                }
            }
            PlayState::Buffering => {
                // Still resolving: `on_resolved` sees the state and loads without playing.
                if self.loaded {
                    self.player.pause();
                }
            }
            PlayState::Paused | PlayState::Stopped => return,
        }
        self.ticker = None;
        self.status.state = PlayState::Paused;
        // Paused by hand while the music fades: the timer is over, the volume comes back.
        self.sleep_paused();
        self.emit_state();
    }

    fn resume(&mut self) {
        if self.status.state != PlayState::Paused {
            return;
        }
        // A held song (saved before a restart, or held after a failure while paused): only now
        // is its link fetched and its download started, at its second (or where a seek since
        // moved it).
        if self.restored {
            let at = self.status.position;
            self.start_current(at);
            self.maybe_refill();
            return;
        }
        if self.loaded {
            self.player.play();
        }
        // A song that never started waits for the audio thread's `Started`.
        if self.loaded && self.started {
            self.set_playing();
            if let Some(r) = &self.report {
                r.resume(self.player.position());
            }
        } else {
            self.status.state = PlayState::Buffering;
        }
        self.emit_state();
    }

    /// A seek to `seconds` ends the song: at or past its end (a known length), with a song
    /// loaded. `seek` then plays the next one, as `Next` would; the play epoch counts it so.
    fn seek_ends_song(&self, seconds: f64) -> bool {
        seconds.is_finite()
            && self.status.state != PlayState::Stopped
            && self
                .status
                .meta
                .as_ref()
                .map(|m| m.length_seconds)
                .is_some_and(|len| len > 0 && seconds.max(0.0) >= f64::from(len))
    }

    fn seek(&mut self, seconds: f64) {
        if !seconds.is_finite() || self.status.state == PlayState::Stopped {
            return;
        }
        // At or past the end: the song is over, as if it had played out.
        if self.seek_ends_song(seconds) {
            return self.advance(false, false);
        }
        // An "end of the song" fade was for the second the song was at: from the new one the
        // timer works out its fade again (`sleep_wake`), at the listener's volume until then.
        let was_fading = self.sleep_fading();
        self.sleep_song_changed();
        let mut at = seconds.max(0.0);
        if let Some(len) = self.status.meta.as_ref().map(|m| m.length_seconds)
            && len > 0
        {
            // The decoder lands at most 1 s before the end (so a seek never lands on
            // silence); the reported position must match where the audio really goes.
            at = at.min((f64::from(len) - 1.0).max(0.0));
        }
        if self.loaded
            && self.started
            && let Some(r) = &self.report
        {
            // Read before the seek goes to the audio thread: where the played range ended.
            r.seek(self.player.position(), at);
        }
        if self.loaded {
            self.player.seek(at);
        }
        // Still resolving: the load starts there. Loaded but not yet open: the audio thread
        // takes the seek after the load, so this is only used for the status until it starts.
        self.start_seconds = at;
        self.status.position = at;
        if let Some(t) = self.ticker.as_mut() {
            // The next tick a whole second after the seek's own position event.
            t.reset();
        }
        self.emit(EngineEvent::Position {
            seconds: at,
            seeked: true,
        });
        self.seeked_to = Some(at);
        self.save_soon();
        if was_fading {
            self.emit_state_unsaved();
        }
    }

    /// The output's volume was changed in a mixer: the status shows it and it is saved, but
    /// it is not sent back to the output, which already has it (and would echo it back).
    ///
    /// While muted the output is at 0, so any change a mixer reports moved it off 0: the song
    /// is heard again, so it is no longer muted, and the mixer's volume is the volume (even
    /// one equal to the kept volume). The user touched the volume: the same rule as `volume`.
    ///
    /// Then `v` is sent back to the output, though it already has it: the mixer's change may
    /// have reached the output before a mute of ours still on its way there, whose 0 would
    /// then land last and leave the song silent under an "unmuted" status. Sent after it,
    /// this set always lands last. (Not when unmuted: the output already has the volume, and
    /// the sink keeps the echo of its own sets from coming back as a mixer's.) The same goes
    /// for a mixer turned during the sleep timer's fade, against a step of ours still on its way.
    fn mixer_volume(&mut self, v: f32) {
        if !v.is_finite() {
            return;
        }
        // While the sleep timer fades, the sound server tells us of our own steps too; a
        // mixer turned by hand during it means the listener is awake (`sleep.rs`).
        let was_fading = self.sleep_fading();
        if was_fading {
            if self.sleep_is_our_echo(v) {
                return;
            }
            self.sleep_volume_touched();
        }
        let v = v.clamp(0.0, 1.0);
        // A fade step of ours can have been sent after the mixer's change reached the output, and
        // would stand over it: the listener's volume must land last, so it is sent again (the
        // timer is over, so no step follows it). Even when it equals the volume we have.
        if was_fading {
            self.player.set_volume(v);
        }
        if v == self.status.volume && !self.status.muted {
            return;
        }
        if self.status.muted {
            self.player.set_volume(v);
        }
        self.status.volume = v;
        self.status.muted = false;
        self.save_soon();
        self.emit_state_unsaved();
    }

    /// Also unmutes: setting the volume while muted means the user wants to hear it.
    fn volume(&mut self, v: f32) {
        if v.is_nan() {
            return;
        }
        // Turning the volume while the sleep timer fades: the listener is awake.
        self.sleep_volume_touched();
        let v = v.clamp(0.0, 1.0);
        self.player.set_volume(v);
        self.status.volume = v;
        self.status.muted = false;
        self.save_soon();
        self.emit_state_unsaved();
    }

    /// The output's volume goes to 0 (or back to `status.volume`); the volume itself is kept,
    /// so unmuting needs nothing remembered elsewhere and a restart keeps both (`Saved`).
    fn mute(&mut self, on: bool) {
        if on == self.status.muted {
            return;
        }
        self.sleep_volume_touched();
        self.player
            .set_volume(if on { 0.0 } else { self.status.volume });
        self.status.muted = on;
        self.save_soon();
        self.emit_state_unsaved();
    }

    /// The song shown changed: its like status is what is known of it (often nothing yet),
    /// and an older song's lookup is dropped, running or answered.
    fn reset_liked(&mut self) {
        self.liked_generation += 1;
        self.liked_asked = false;
        if let Some(task) = self.liked_lookup.take() {
            task.abort();
        }
        self.status.liked = self
            .status
            .video_id
            .as_deref()
            .and_then(|id| self.likes.get(id));
    }

    /// The song shown started (or its queue's answer came): its like status, if not known,
    /// is asked for, once per start, in a task of its own (ruling P1). Not while the play's
    /// own queue request names the song: its answer carries the status (`on_page`).
    fn want_liked(&mut self) {
        if self.status.liked.is_some() || self.liked_asked {
            return;
        }
        let Some(id) = self.status.video_id.clone() else {
            return;
        };
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.like_for.as_deref() == Some(id.as_str()))
        {
            return;
        }
        self.liked_asked = true;
        let source = self.source.clone();
        let tx = self.like_news_tx.clone();
        let generation = self.liked_generation;
        let task = tokio::spawn(async move {
            let result = source.song_next(&id).await;
            let _ = tx.send(LikeNews::Looked {
                generation,
                video_id: id,
                result,
            });
        });
        self.liked_lookup = Some(task.abort_handle());
    }

    /// A like status from YouTube (a queue's answer, or a lookup): kept, and shown when it is
    /// the shown song's.
    fn learn_like(&mut self, video_id: &str, status: LikeStatus) {
        if !self.likes.learn(video_id, status, false) {
            return;
        }
        self.show_liked(video_id, status);
    }

    fn show_liked(&mut self, video_id: &str, status: LikeStatus) {
        if self.status.video_id.as_deref() == Some(video_id) && self.status.liked != Some(status) {
            self.status.liked = Some(status);
            self.emit_state();
        }
    }

    /// A like: sent from a task of its own, so the engine never waits on YouTube.
    fn like(
        &mut self,
        video_id: Option<String>,
        status: LikeStatus,
        reply: oneshot::Sender<Result<(), Error>>,
    ) {
        // A like with nothing named likes the song shown; with none shown it would like
        // nothing, which the asker should hear (Review Focus 4).
        let Some(id) = video_id.or_else(|| self.status.video_id.clone()) else {
            let _ = reply.send(Err(Error::BadRequest(
                "nothing is playing: say which song (videoId)".into(),
            )));
            return;
        };
        if !crate::streams::is_video_id(&id) {
            let _ = reply.send(Err(Error::BadRequest("not a video id".into())));
            return;
        }
        self.like_seq += 1;
        let seq = self.like_seq;
        self.likes_sent.insert(id.clone(), seq);
        let source = self.source.clone();
        let tx = self.like_news_tx.clone();
        let task = tokio::spawn(async move {
            let result = source.like(&id, status).await;
            let _ = tx.send(LikeNews::Set {
                seq,
                video_id: id,
                status,
                result,
                reply,
            });
        });
        self.like_tasks.insert(seq, task.abort_handle());
    }

    fn on_like_news(&mut self, news: LikeNews) {
        match news {
            LikeNews::Looked {
                generation,
                video_id,
                result,
            } => {
                // The tab is the song's whatever plays now (only the like status is about the
                // song shown), so even a late answer's is kept.
                if let Ok(next) = &result {
                    self.likes.learn_tab(&video_id, next.lyrics_tab.clone());
                }
                if generation != self.liked_generation {
                    return;
                }
                self.liked_lookup = None;
                match result {
                    Ok(SongNext {
                        like: Some(status), ..
                    }) => self.learn_like(&video_id, status),
                    // Unknown stays unknown (null) until the song starts again.
                    Ok(_) => {}
                    // The code only, and no error event: the song plays on, and the like
                    // button just shows nothing.
                    Err(e) => eprintln!("ytmfast: could not read the like status ({})", e.code()),
                }
            }
            LikeNews::Set {
                seq,
                video_id,
                status,
                result,
                reply,
            } => {
                self.like_tasks.remove(&seq);
                // Only the newest like sent for the song counts: an older one's answer that
                // comes back after a newer like was sent (before or after that one's answer)
                // is the asker's news alone.
                let newest = self.likes_sent.get(&video_id) == Some(&seq);
                if newest {
                    self.likes_sent.remove(&video_id);
                }
                if result.is_ok() && newest {
                    self.likes.learn(&video_id, status, true);
                    if self.status.video_id.as_deref() == Some(video_id.as_str()) {
                        // A lookup still on its way was sent before the like: drop it.
                        self.liked_generation += 1;
                        self.liked_asked = true;
                        if let Some(task) = self.liked_lookup.take() {
                            task.abort();
                        }
                    }
                    // Shown before the reply goes out: a client that reads the status after
                    // its "ok" sees the like.
                    self.show_liked(&video_id, status);
                }
                let _ = reply.send(result);
            }
        }
    }

    fn on_audio(&mut self, event: AudioEvent) {
        if event == AudioEvent::Loading {
            self.loads_seen += 1;
            return;
        }
        // About the output, not a track: taken whatever is loaded.
        if let AudioEvent::VolumeChanged(v) = event {
            return self.mixer_volume(v);
        }
        // Not about the current song: an earlier track's news, sent before the audio thread
        // took the newest load (or while the new song is still resolving).
        if !self.loaded || self.loads_seen < self.loads_sent {
            return;
        }
        match event {
            AudioEvent::Started => {
                self.started = true;
                // Heard: the play is reported from here (unless it is the same play going
                // on after an output restart, which kept its report).
                let at = self.player.position();
                match &self.report {
                    // The kept report: it may have been told of a pause before the output
                    // went, and the song plays again from `at`.
                    Some(r) => r.resume(at),
                    None => self.start_report(at),
                }
                // A song played: the skipping run (if any) is over.
                self.skip_streak = 0;
                self.skip_cap = None;
                if self.status.state == PlayState::Buffering {
                    self.set_playing();
                    self.emit_state();
                }
                self.want_liked();
                // A song started with under 10 s left preloads the next at once.
                self.maybe_preload(at);
            }
            AudioEvent::Advanced(ticket) => self.on_advanced(ticket),
            // The engine set these states when it sent the command.
            // Loading and VolumeChanged were taken above.
            AudioEvent::Paused
            | AudioEvent::Resumed
            | AudioEvent::Loading
            | AudioEvent::VolumeChanged(_) => {}
            AudioEvent::Ended => {
                self.status.position = self.player.position();
                self.end_report(self.status.position);
                self.loaded = false;
                self.started = false;
                self.ticker = None;
                // Nothing was handed over: no preload yet, it reached the audio thread after
                // the end (a song shorter than the time its link took), or it couldn't be
                // opened. The next item loads the usual way, from the preload's download if
                // there is one (no second download), unless that download failed.
                let failed = self.preload.as_ref().is_some_and(|p| match &p.state {
                    PreloadState::Ready { source, .. } => source.buffer.failed(),
                    _ => false,
                });
                if failed {
                    self.drop_preload();
                }
                // "End of the song" (sleep timer): the next song is made current and waits,
                // paused.
                let sleep_over = self.sleep_take_song_end();
                self.advance(true, true);
                self.sleep_song_over(sleep_over);
            }
            AudioEvent::Error(e) => {
                self.status.position = self.player.position();
                let was_paused = self.status.state == PlayState::Paused;
                let replay =
                    e == Error::OutputRestarted && !self.replayed && self.queue.current().is_some();
                // The replay below is the same play going on, not a second one: it keeps its
                // report (and its cpn), so the song isn't counted twice in the history.
                let kept = if replay { self.report.take() } else { None };
                let asked = self.liked_asked && self.liked_lookup.is_none();
                // Its open watch range ends where the output went (as a pause there), so the
                // play up to the failure counts; the replay's `Started` resumes it from where
                // the song plays again. Without this the resume would restart the range and
                // drop the seconds since the last ping.
                if let Some(r) = &kept {
                    r.pause(self.status.position);
                }
                self.fail(&e);
                // The sound server restarted under the song (often a `systemctl restart` or
                // an update): after reporting it, play the song again from where it was, on
                // a new stream. The link is usually still cached, so this is quick.
                if replay {
                    let at = self.status.position;
                    self.start_current(at);
                    self.report = kept;
                    self.replayed = true;
                    // The same start going on: a lookup it already had answered is not made
                    // again (ruling P1: one per start). One still on its way was aborted with
                    // the old song shown, so then the replay asks again.
                    self.liked_asked = asked;
                    // A paused song comes back paused: it loads at its place and waits for a
                    // play, rather than starting by itself after a restart.
                    if was_paused {
                        self.pause();
                    }
                }
            }
        }
    }

    /// The current song failed: report it, and stop, keeping the song and where it stopped
    /// in the status, so a play goes on from there.
    fn fail(&mut self, e: &Error) {
        eprintln!("{}", failure_log("playback stopped", e));
        self.end_report(self.status.position);
        self.drop_preload();
        self.current = None;
        self.loaded = false;
        self.started = false;
        self.ticker = None;
        self.resume_from = Some(self.status.position);
        self.status.state = PlayState::Stopped;
        self.emit(EngineEvent::Error {
            code: e.code(),
            message: e.to_string(),
        });
        self.emit_state();
    }

    fn set_playing(&mut self) {
        self.status.state = PlayState::Playing;
        if self.ticker.is_none() {
            let mut t = tokio::time::interval_at(Instant::now() + TICK, TICK);
            // After a stall, carry on a second from now rather than firing a burst.
            t.set_missed_tick_behavior(MissedTickBehavior::Delay);
            self.ticker = Some(t);
        }
    }

    fn on_tick(&mut self) {
        self.ticks_since_save += 1;
        if self.ticks_since_save >= SAVE_EVERY_TICKS {
            self.dirty = true;
        }
        let seconds = self.player.position();
        self.status.position = seconds;
        // A whole second after a seek (the tick restarts then) the audio thread has taken it,
        // so its position is the true one; a save made now (the debounced one or the 30 s one)
        // must not write the seek's target any more.
        self.seeked_to = None;
        if let Some(r) = &self.report {
            r.tick(seconds);
        }
        self.emit(EngineEvent::Position {
            seconds,
            seeked: false,
        });
        self.maybe_prefetch(seconds);
        self.maybe_preload(seconds);
    }

    /// The audio thread moved on to the preload with this id: its song is current now, as if
    /// it had been loaded (but with no load, and no `Buffering`: it is already playing).
    fn on_advanced(&mut self, ticket: u64) {
        // "End of the song" (sleep timer): the song that just played was the last one wanted,
        // so the next, already playing from its first frame, is paused at once.
        let sleep_over = self.sleep_take_song_end();
        self.advance_to_preload(ticket);
        self.sleep_song_over(sleep_over);
    }

    fn advance_to_preload(&mut self, ticket: u64) {
        // The old song played to its end, whichever item comes next: its report ends there
        // (the player's position is already the new track's, so its length stands in).
        let old_end = self.song_end();
        self.end_report(old_end);
        let next = self.queue.peek_next(true).map(|i| i.id);
        let source = match self.preload.take() {
            Some(Preload {
                queue_id,
                state: PreloadState::Ready { ticket: t, source },
            }) if t == ticket && Some(queue_id) == next => source,
            other => {
                // A preload the engine had dropped (the queue changed just as the audio thread
                // moved on to it): play the item that really is next instead.
                self.preload = other;
                self.status.position = self.player.position();
                self.loaded = false;
                self.started = false;
                self.ticker = None;
                return self.advance(true, true);
            }
        };
        let Some(item) = self.queue.next(true).cloned() else {
            return;
        };
        // What `start_current` and `on_resolved` would set, without the load.
        self.generation += 1;
        if let Some(task) = self.resolving.take() {
            task.abort();
        }
        self.waiting = false;
        self.at_end = false;
        self.resume_from = None;
        self.replayed = false;
        self.skip_streak = 0;
        self.skip_cap = None;
        self.start_seconds = 0.0;
        self.seeked_to = None;
        self.status.video_id = Some(item.song.video_id.clone());
        self.reset_liked();
        self.status.queue_id = Some(item.id);
        self.status.album = item.song.album.clone();
        self.status.album_id = item.song.album_id.clone();
        self.resolved_meta = Some(source.meta.clone());
        self.status.meta = song_meta(&item.song, self.resolved_meta.as_ref());
        self.current = Some(source);
        let at = self.player.position();
        self.status.position = at;
        if let Some(t) = self.ticker.as_mut() {
            // Ticks a whole second into the new song, not on the old one's beat.
            t.reset();
        }
        // Heard from its first frame: a new play, with its own report (and cpn).
        self.start_report(at);
        self.emit_queue();
        self.emit_state();
        self.want_liked();
        self.maybe_refill();
        // A short song: the one after it is due at once.
        self.maybe_preload(at);
    }

    /// The current song's end: its length, else the last position seen.
    fn song_end(&self) -> f64 {
        self.status
            .meta
            .as_ref()
            .map(|m| f64::from(m.length_seconds))
            .filter(|l| *l > 0.0)
            .unwrap_or(self.status.position)
    }

    /// Where the current song has got to, for its report. Between the audio thread moving on
    /// to the preload and the engine taking its `Advanced`, the player's position is already
    /// the next song's: the current one then played to its end. The position is read before
    /// the id (`AudioPlayer::advanced_to`), so a position that is the next song's always comes
    /// with that id.
    fn played_to(&self) -> f64 {
        let at = self.player.position();
        match &self.preload {
            Some(Preload {
                state: PreloadState::Ready { ticket, .. },
                ..
            }) if self.player.advanced_to() == *ticket => self.song_end(),
            _ => at,
        }
    }

    /// Starts the report of the song now heard, at `at`.
    fn start_report(&mut self, at: f64) {
        self.end_report(at);
        let (Some(reporter), Some(video_id)) = (&self.reporter, &self.status.video_id) else {
            return;
        };
        let length = self
            .status
            .meta
            .as_ref()
            .map_or(0.0, |m| f64::from(m.length_seconds));
        self.report = Some(reporter.start(video_id, report::cpn(), at, length));
    }

    /// Ends the current song's report (if it has one) at `at`.
    fn end_report(&mut self, at: f64) {
        if let Some(r) = self.report.take() {
            r.end(at);
        }
    }

    /// From 10 s before the current song's end (`PRELOAD_LEAD_SECS`), makes the next item
    /// ready and hands it to the audio thread. Once per next item.
    fn maybe_preload(&mut self, position: f64) {
        // The same moment the radio held back by a clear is asked for (`clear.rs`).
        self.release_refill_hold(position);
        if !(self.loaded && self.started) || self.preload.is_some() {
            return;
        }
        let Some(len) = self
            .status
            .meta
            .as_ref()
            .map(|m| m.length_seconds)
            .filter(|l| *l > 0)
        else {
            return;
        };
        if f64::from(len) - position > PRELOAD_LEAD_SECS {
            return;
        }
        let Some(next) = self.queue.peek_next(true).cloned() else {
            return;
        };
        // Repeat one, or the same song twice in a row: a second reader over the bytes that
        // are already here, not a second download.
        if let Some(current) = self
            .current
            .as_ref()
            .filter(|c| c.video_id == next.song.video_id)
        {
            let source = current.clone();
            return self.preload_source(next.id, source);
        }
        self.preload_generation += 1;
        let generation = self.preload_generation;
        let resolver = self.resolver.clone();
        let tx = self.preloads_tx.clone();
        let video_id = next.song.video_id.clone();
        let known = known_details(&next.song);
        let task = tokio::spawn(async move {
            // Usually from the link cache: the prefetch at half the song resolved it.
            let result = resolver.resolve_with(&video_id, known).await;
            let _ = tx.send(Preresolved { generation, result });
        });
        self.preload = Some(Preload {
            queue_id: next.id,
            state: PreloadState::Resolving {
                generation,
                task: task.abort_handle(),
            },
        });
    }

    /// The next item's link: start its download and hand it to the audio thread.
    fn on_preloaded(&mut self, p: Preresolved) {
        let queue_id = match &self.preload {
            Some(Preload {
                queue_id,
                state: PreloadState::Resolving { generation, .. },
            }) if *generation == p.generation => *queue_id,
            _ => return,
        };
        match p.result {
            Ok(stream) => {
                let known = self
                    .queue
                    .items()
                    .iter()
                    .find(|i| i.id == queue_id)
                    .map_or(0, |i| i.song.length_seconds);
                let source = self.source(stream, known);
                self.preload_source(queue_id, source);
            }
            Err(e) => {
                // The code only (R6); the song's own turn tries again and reports it.
                eprintln!("ytmfast: could not preload the next song ({})", e.code());
                self.preload = Some(Preload {
                    queue_id,
                    state: PreloadState::Failed,
                });
            }
        }
    }

    fn preload_source(&mut self, queue_id: u64, source: Source) {
        let ticket = self.player.preload(
            source.buffer.reader(),
            &source.mime,
            source.gain,
            source.length_hint,
        );
        self.preload = Some(Preload {
            queue_id,
            state: PreloadState::Ready { ticket, source },
        });
    }

    /// Drops the preload, wherever it got to.
    fn drop_preload(&mut self) {
        match self.preload.take().map(|p| p.state) {
            Some(PreloadState::Resolving { task, .. }) => task.abort(),
            Some(PreloadState::Ready { .. }) => self.player.cancel_preload(),
            Some(PreloadState::Failed) | None => {}
        }
    }

    /// Keeps the preload only while it is still for the next item, and preloads the next one
    /// if it is time (a queue change near the end of a song).
    fn check_preload(&mut self) {
        let next = self.queue.peek_next(true).map(|i| i.id);
        if self
            .preload
            .as_ref()
            .is_some_and(|p| Some(p.queue_id) != next)
        {
            self.drop_preload();
        }
        if self.loaded && self.started {
            let at = self.player.position();
            self.maybe_preload(at);
        }
    }

    /// Past half the song, fetches the next song's link, so it starts without waiting for
    /// one (the resolver keeps it in its link cache). Once per next item; a newer prefetch
    /// replaces an older one.
    fn maybe_prefetch(&mut self, position: f64) {
        let Some(len) = self
            .status
            .meta
            .as_ref()
            .map(|m| m.length_seconds)
            .filter(|l| *l > 0)
        else {
            return;
        };
        if position < f64::from(len) / 2.0 {
            return;
        }
        let Some(next) = self.queue.peek_next(true) else {
            return;
        };
        // Repeat one (or the same song queued twice): its link is the one playing.
        if self.prefetch.as_ref().is_some_and(|(id, _)| *id == next.id)
            || self.status.video_id.as_deref() == Some(next.song.video_id.as_str())
        {
            return;
        }
        let (id, video_id) = (next.id, next.song.video_id.clone());
        if let Some((_, old)) = self.prefetch.take() {
            old.abort();
        }
        let resolver = self.resolver.clone();
        let known = known_details(&next.song);
        let task = tokio::spawn(async move {
            // Only the cache matters here; a failure shows when the song's turn comes.
            let _ = resolver.resolve_with(&video_id, known).await;
        });
        self.prefetch = Some((id, task.abort_handle()));
    }

    /// The status, with the position fresh from the audio thread once the song has started
    /// (before that, the audio thread's position is still the old song's or zero).
    fn snapshot(&mut self) -> Status {
        if self.loaded && self.started {
            // Just after a seek the audio thread still says the old second: the clients would
            // jump back to it until the next tick.
            self.status.position = self.seeked_to.unwrap_or_else(|| self.player.position());
        }
        self.status.shuffle = self.queue.shuffle();
        self.status.repeat = self.queue.repeat();
        self.status.sleep = self.sleep_view();
        self.status.clone()
    }

    /// The queue as the widgets see it. Built once per revision (`queue_rev`: every change
    /// bumps it, with the event that tells the clients) and shared after that: a client asking
    /// `queue.get` over and over used to copy every item each time. The cheap checks beside the
    /// revision keep a view that missed a bump (none should) from being handed out stale.
    fn queue_view(&mut self) -> QueueView {
        let current_id = self.queue.current().map(|i| i.id);
        let (shuffle, repeat) = (self.queue.shuffle(), self.queue.repeat());
        if let Some(v) = &self.view_cache
            && v.rev == self.queue_rev
            && v.items.len() == self.queue.items().len()
            && v.current_id == current_id
            && v.shuffle == shuffle
            && v.repeat == repeat
        {
            return v.clone();
        }
        let view = QueueView {
            items: self.queue.items().into(),
            current_id,
            shuffle,
            repeat,
            rev: self.queue_rev,
        };
        self.view_cache = Some(view.clone());
        view
    }

    /// A change to save after `SAVE_DEBOUNCE` of quiet (restarting that wait), not at once.
    fn save_soon(&mut self) {
        self.save_at = Some(Instant::now() + SAVE_DEBOUNCE);
    }

    /// Also marks the state for saving: every queue change, and every song change (which
    /// moves the current item), comes through here.
    fn emit_queue(&mut self) {
        self.dirty = true;
        self.emit_queue_event();
    }

    /// `emit_queue` for a change that can wait to be saved (shuffle and repeat only move how
    /// the queue is played, not what it holds).
    fn emit_queue_soon(&mut self) {
        self.save_soon();
        self.emit_queue_event();
    }

    fn emit_queue_event(&mut self) {
        self.queue_rev += 1;
        // Whatever changed the queue, a clear's undo no longer knows where its songs go
        // (`queue_clear` keeps its own undo after telling this).
        self.cleared = None;
        let QueueView {
            items,
            current_id,
            shuffle,
            repeat,
            rev,
        } = self.queue_view();
        self.emit(EngineEvent::Queue {
            items,
            current_id,
            shuffle,
            repeat,
            rev,
        });
    }

    fn emit_state(&mut self) {
        let status = self.snapshot();
        // A pause or a stop is saved; Buffering and Playing are not (a song change already
        // was, through `emit_queue`, and playing is saved every 30 s).
        if matches!(status.state, PlayState::Paused | PlayState::Stopped) {
            self.dirty = true;
        }
        self.emit(EngineEvent::State(status));
    }

    /// `emit_state` for a change that is saved on its own schedule (`save_soon`): a volume or
    /// mute change, shuffle or repeat, made while paused or stopped, must not save at once
    /// just because the state it reports is a paused one.
    fn emit_state_unsaved(&mut self) {
        let status = self.snapshot();
        self.emit(EngineEvent::State(status));
    }

    /// Answers the `LyricsSong` asks waiting on the current song's details: once they are
    /// known, or once another song is current (then with what is known of the asked one).
    /// Run after every turn of the loop, so whatever filled the details (the link, the list)
    /// answers them at once. An ask whose asker gave up is dropped.
    fn answer_lyrics_waits(&mut self) {
        let waits = std::mem::take(&mut self.lyrics_waits);
        for (video_id, reply) in waits {
            if reply.is_closed() {
                continue;
            }
            let facts = self.lyrics_song(&video_id);
            if facts.is_some() || self.status.video_id.as_deref() != Some(&video_id) {
                let _ = reply.send(facts);
            } else {
                self.lyrics_waits.push((video_id, reply));
            }
        }
    }

    /// A song's details for the lyrics services (`EngineCmd::LyricsSong`). The shown song's
    /// come from the state (filled from its link once resolved, for a song queued by id
    /// alone); any other queued song's from its queue item, when it has a title.
    fn lyrics_song(&self, video_id: &str) -> Option<crate::lyrics::SongFacts> {
        if self.status.video_id.as_deref() == Some(video_id)
            && let Some(meta) = self.status.meta.as_ref().filter(|m| !m.title.is_empty())
        {
            return Some(crate::lyrics::SongFacts {
                title: meta.title.clone(),
                artist: meta.artist.clone(),
                album: self.status.album.clone(),
                length_seconds: meta.length_seconds,
            });
        }
        let item = self
            .queue
            .items()
            .iter()
            .find(|i| i.song.video_id == video_id && !i.song.title.is_empty())?;
        Some(crate::lyrics::SongFacts {
            title: item.song.title.clone(),
            // As the state names them (`song_meta`).
            artist: item.song.artists.join(", "),
            album: item.song.album.clone(),
            length_seconds: item.song.length_seconds,
        })
    }

    /// Hands a snapshot to the writer (which writes it on its own thread).
    fn write_state(&mut self) {
        self.dirty = false;
        self.save_at = None;
        // The last save worked: a failure after this one is news again.
        if self.save_health.as_ref().is_some_and(|h| !h.failing()) {
            self.save_error_told = false;
        }
        self.ticks_since_save = 0;
        if self.writer.is_some() {
            let saved = self.saved();
            if let Some(w) = &self.writer {
                w.submit(saved);
            }
        }
        self.seeked_to = None;
    }

    /// A save failed (the writer thread logged it, once a minute at most): the clients hear of
    /// it once, since the queue and position stop persisting and nothing else shows it.
    fn on_save_failed(&mut self) {
        if self.save_error_told {
            return;
        }
        self.save_error_told = true;
        let e = Error::Internal("could not save the play state".into());
        self.emit(EngineEvent::Error {
            code: e.code(),
            message: e.to_string(),
        });
    }

    /// What `state.json` gets: at most `state::MAX_ITEMS` songs around the current one, and
    /// the second to resume at.
    fn saved(&mut self) -> Saved {
        let status = self.snapshot();
        let items = self.queue.items();
        let current = self.queue.current_index();
        let range = state::window(items.len(), current.unwrap_or(0), state::MAX_ITEMS);
        let queue = items[range.clone()]
            .iter()
            .map(|i| i.song.clone())
            .collect();
        let original_order = self.queue.original_positions().map(|order| {
            order
                .into_iter()
                .filter(|p| range.contains(p))
                .map(|p| p - range.start)
                .collect()
        });
        let position = match status.state {
            // Stopped mid-song by an error: a play goes on from there. Stopped at the end of
            // the queue (or before anything played): from the start.
            PlayState::Stopped => self.resume_from.unwrap_or(0.0),
            _ => self.seeked_to.unwrap_or(status.position),
        };
        Saved {
            version: state::VERSION,
            queue,
            current_index: current.map_or(0, |c| c - range.start),
            position,
            volume: status.volume,
            muted: status.muted,
            shuffle: status.shuffle,
            original_order,
            repeat: status.repeat,
            source_playlist: self.source_playlist.clone(),
            continuation: self.continuation.clone(),
            exhausted: self.exhausted,
            continuation_radio: self.continuation_radio,
            saved_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        }
    }

    fn emit(&self, event: EngineEvent) {
        // No listener is fine: nobody is connected.
        let _ = self.events.send(event);
    }
}

/// A queue item for a song known only by its id (its details come with its link, or with
/// the list it is found in).
fn bare_song(video_id: &str) -> SongItem {
    SongItem {
        video_id: video_id.into(),
        ..SongItem::default()
    }
}

/// What the engine already knows of a queue song for a resolve: its title and artist, or
/// nothing for a bare song (a played id with no details), which the resolve fills itself.
fn known_details(song: &SongItem) -> Option<TrackMeta> {
    if song.title.is_empty() {
        return None;
    }
    song_meta(song, None)
}

/// What the bar shows for a queue song: its own details, with gaps filled from its link's
/// (`resolved`). A song with no title (a bare id) shows its link's details alone.
fn song_meta(song: &SongItem, resolved: Option<&TrackMeta>) -> Option<TrackMeta> {
    if song.title.is_empty() {
        return resolved.cloned();
    }
    let artist = if song.artists.is_empty() {
        resolved.map(|m| m.artist.clone()).unwrap_or_default()
    } else {
        song.artists.join(", ")
    };
    Some(TrackMeta {
        title: song.title.clone(),
        artist,
        length_seconds: if song.length_seconds > 0 {
            song.length_seconds
        } else {
            resolved.map_or(0, |m| m.length_seconds)
        },
        thumbnail: song
            .thumbnail
            .clone()
            .or_else(|| resolved.and_then(|m| m.thumbnail.clone())),
    })
}

/// The journal line for a failed song: the error's code only. Its message can hold a stream
/// link (a signed token), a title or a path, and the journal is kept and read by others.
fn failure_log(what: &str, e: &Error) -> String {
    format!("ytmfast: {what} ({})", e.code())
}

/// Waits until the state writer reports a failed save; never, while nothing is saved.
async fn save_failed(health: &Option<Arc<state::SaveHealth>>) {
    match health {
        Some(h) => h.failed.notified().await,
        None => std::future::pending().await,
    }
}

/// Waits until a change that waited to be saved is due; never, while none is.
async fn save_due(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Waits for the position clock's next tick; never, while there is no clock.
async fn next_tick(ticker: &mut Option<Interval>) {
    match ticker {
        Some(t) => {
            t.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// Moves the audio thread's events (a blocking crossbeam channel) onto a tokio channel, on a
/// small thread of its own: the engine then waits on them like on anything else, without a
/// polling timer. The thread ends when the audio thread does.
fn forward_audio_events(
    player: &AudioPlayer,
) -> (mpsc::UnboundedReceiver<AudioEvent>, Option<JoinHandle<()>>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let source = player.events();
    let thread = std::thread::Builder::new()
        .name("ytmfast-events".into())
        .spawn(move || {
            while let Ok(event) = source.recv() {
                if tx.send(event).is_err() {
                    return;
                }
            }
        });
    // Without the thread the engine still takes commands; it just never hears that a song
    // started or ended, which the error makes visible.
    let thread = match thread {
        Ok(t) => Some(t),
        Err(_) => {
            eprintln!("ytmfast: could not start the audio event thread");
            None
        }
    };
    (rx, thread)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::sink::{NullSink, NullStats};
    use crate::error::Error;
    use crate::innertube::Tracking;
    use crate::queue::MAX_ITEMS;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio::time::Instant;
    use url::Url;

    const OPUS_MIME: &str = "audio/webm; codecs=\"opus\"";
    /// The id whose link points at a server path that never answers.
    const STALL: &str = "STALLSTALL1";

    fn fixture() -> Arc<Vec<u8>> {
        let path = format!(
            "{}/tests/fixtures/sine440_48k.webm",
            env!("CARGO_MANIFEST_DIR")
        );
        Arc::new(std::fs::read(path).unwrap())
    }

    /// A local HTTP server: `/stall` takes the request and never answers; any other path
    /// gets the fixture in one 200. Records the paths asked for.
    struct Server {
        base: Url,
        paths: Arc<Mutex<Vec<String>>>,
    }

    async fn server() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let seen = paths.clone();
        let data = fixture();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (data, seen) = (data.clone(), seen.clone());
                tokio::spawn(async move {
                    let mut got = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => got.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&got).into_owned();
                    let path = head.split(' ').nth(1).unwrap_or("").to_string();
                    seen.lock().unwrap().push(path.clone());
                    if path.starts_with("/stall") {
                        // Hold the connection open until the client hangs up.
                        let _ = sock.read(&mut buf).await;
                        return;
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&data).await;
                });
            }
        });
        Server { base, paths }
    }

    /// One resolve and what it was told the caller already knew (title, artist).
    type KnownCall = (String, Option<(String, String)>);

    /// A resolver with a per-id delay and failure; links point at the test server.
    struct Fake {
        base: Url,
        delays: HashMap<String, Duration>,
        failures: HashMap<String, Error>,
        calls: Mutex<Vec<String>>,
        /// What each resolve was told the caller already knew (id, title, artist).
        known: Mutex<Vec<KnownCall>>,
    }

    impl Fake {
        fn stream(&self, id: &str) -> Stream {
            let path = if id == STALL { "stall" } else { id };
            Stream {
                video_id: id.into(),
                url: format!("{}{path}", self.base),
                itag: 251,
                mime: OPUS_MIME.into(),
                content_length: None,
                expires_unix: u64::MAX,
                loudness_db: None,
                meta: meta(id),
                tracking: Tracking::default(),
            }
        }
    }

    fn meta(id: &str) -> TrackMeta {
        TrackMeta {
            title: format!("Song {id}"),
            artist: "Artist".into(),
            length_seconds: 2,
            thumbnail: None,
        }
    }

    #[async_trait]
    impl Resolver for Fake {
        async fn resolve(&self, id: &str) -> Result<Stream, Error> {
            self.calls.lock().unwrap().push(id.to_string());
            if let Some(d) = self.delays.get(id) {
                tokio::time::sleep(*d).await;
            }
            match self.failures.get(id) {
                Some(e) => Err(e.clone()),
                None => Ok(self.stream(id)),
            }
        }

        async fn resolve_with(&self, id: &str, known: Option<TrackMeta>) -> Result<Stream, Error> {
            self.known
                .lock()
                .unwrap()
                .push((id.to_string(), known.map(|k| (k.title, k.artist))));
            self.resolve(id).await
        }

        async fn resolve_fresh(&self, id: &str) -> Result<Stream, Error> {
            self.resolve(id).await
        }
    }

    /// A queue source: answers by playlist id (or the continuation token), after an optional
    /// delay; anything else is "no queue". Records every request.
    ///
    /// Like statuses: by video id, after an optional delay; any other song is unknown at once.
    /// Likes are taken (and recorded), unless `like_fails` says otherwise.
    #[derive(Default)]
    struct FakeSource {
        pages: HashMap<String, (Duration, Result<NextPage, Error>)>,
        requests: Mutex<Vec<NextRequest>>,
        statuses: HashMap<String, (Duration, Result<Option<LikeStatus>, Error>)>,
        /// Lyrics tabs (the lyrics page's browse id) by video id, read with the like status.
        tabs: HashMap<String, String>,
        lookups: Mutex<Vec<String>>,
        liked: Mutex<Vec<(String, LikeStatus)>>,
        like_fails: Mutex<Option<Error>>,
        /// Gates, by call key (`lookup_key`, `like_key`): a call whose key is here waits for
        /// a permit before it answers, so a test decides when (`FakeSource::hold`).
        holds: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
        /// Keys of gated calls that reached their gate, and of those that ended (answered,
        /// or dropped by an abort).
        entered: Mutex<Vec<String>>,
        ended: Mutex<Vec<String>>,
    }

    fn lookup_key(video_id: &str) -> String {
        format!("next {video_id}")
    }

    fn like_key(video_id: &str, status: LikeStatus) -> String {
        format!("like {video_id} {status:?}")
    }

    /// Notes its key in `FakeSource::ended` when dropped: when the call's future is done, or
    /// was dropped by an abort while it waited.
    struct Ended<'a>(&'a Mutex<Vec<String>>, String);

    impl Drop for Ended<'_> {
        fn drop(&mut self) {
            let key = std::mem::take(&mut self.1);
            self.0.lock().unwrap().push(key);
        }
    }

    #[async_trait]
    impl QueueSource for FakeSource {
        async fn next(&self, req: NextRequest) -> Result<NextPage, Error> {
            self.requests.lock().unwrap().push(req.clone());
            let key = req.continuation.or(req.playlist_id).unwrap_or_default();
            match self.pages.get(&key) {
                Some((delay, answer)) => {
                    tokio::time::sleep(*delay).await;
                    answer.clone()
                }
                None => Err(Error::Unavailable("YouTube sent no queue".into())),
            }
        }

        async fn song_next(&self, video_id: &str) -> Result<SongNext, Error> {
            self.lookups.lock().unwrap().push(video_id.into());
            let _gate = self.gate(lookup_key(video_id)).await;
            let like = match self.statuses.get(video_id) {
                Some((delay, answer)) => {
                    tokio::time::sleep(*delay).await;
                    answer.clone()?
                }
                None => None,
            };
            Ok(SongNext {
                like,
                lyrics_tab: self.tabs.get(video_id).cloned(),
                related_tab: None,
            })
        }

        async fn like(&self, video_id: &str, status: LikeStatus) -> Result<(), Error> {
            let _gate = self.gate(like_key(video_id, status)).await;
            if let Some(e) = self.like_fails.lock().unwrap().clone() {
                return Err(e);
            }
            self.liked.lock().unwrap().push((video_id.into(), status));
            Ok(())
        }
    }

    impl FakeSource {
        fn requests(&self) -> Vec<NextRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn lookups(&self) -> Vec<String> {
            self.lookups.lock().unwrap().clone()
        }

        fn liked(&self) -> Vec<(String, LikeStatus)> {
            self.liked.lock().unwrap().clone()
        }

        /// From now on, calls with this key wait until the test adds a permit to the gate
        /// returned. A permit lets one call through and comes back when it is done.
        fn hold(&self, key: String) -> Arc<tokio::sync::Semaphore> {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            self.holds.lock().unwrap().insert(key, gate.clone());
            gate
        }

        /// Waits at the call's gate, if it has one; the guard notes when the call ends.
        async fn gate(
            &self,
            key: String,
        ) -> Option<(Ended<'_>, tokio::sync::OwnedSemaphorePermit)> {
            let gate = self.holds.lock().unwrap().get(&key).cloned()?;
            self.entered.lock().unwrap().push(key.clone());
            let ended = Ended(&self.ended, key);
            let permit = gate.acquire_owned().await.unwrap();
            Some((ended, permit))
        }

        fn entered(&self, key: &str) -> bool {
            self.entered.lock().unwrap().iter().any(|k| k == key)
        }

        fn ended(&self, key: &str) -> bool {
            self.ended.lock().unwrap().iter().any(|k| k == key)
        }
    }

    #[derive(Default)]
    struct Setup {
        /// Queue pages: (playlist id or continuation, delay in ms, answer).
        pages: Vec<(String, u64, Result<NextPage, Error>)>,
        /// Like statuses: (video id, delay in ms, answer).
        statuses: Vec<(String, u64, Result<Option<LikeStatus>, Error>)>,
        /// Lyrics tabs: (video id, lyrics page id).
        tabs: Vec<(String, String)>,
        delays: Vec<(&'static str, u64)>,
        failures: Vec<(&'static str, Error)>,
        /// A sink that plays as fast as it can, instead of in real time.
        fast: bool,
        /// An output that can't be opened (no sound server to reach).
        no_output: bool,
        /// A saved state the engine takes up before it runs.
        saved: Option<Saved>,
        /// Where it saves.
        writer: Option<Writer>,
        /// Reports plays to a recording fake.
        reports: bool,
        /// How long the sleep timer's fade lasts, in ms (10 s when left out): the test songs
        /// are 2 s long.
        fade_ms: Option<u64>,
    }

    struct Rig {
        cmds: mpsc::Sender<EngineCmd>,
        events: broadcast::Receiver<EngineEvent>,
        /// The ids whose download was started, in order.
        started: Arc<Mutex<Vec<String>>>,
        stats: Arc<NullStats>,
        resolver: Arc<Fake>,
        source: Arc<FakeSource>,
        server: Server,
        task: JoinHandle<()>,
        reports: Arc<FakeReports>,
    }

    /// Hands out made-up history links and records what the reports ask and send. Nothing
    /// leaves the process.
    #[derive(Default)]
    struct FakeReports {
        tracked: Mutex<Vec<String>>,
        pings: Mutex<Vec<Url>>,
    }

    #[async_trait]
    impl crate::report::ReportApi for FakeReports {
        async fn tracking(&self, video_id: &str) -> Result<Tracking, Error> {
            self.tracked.lock().unwrap().push(video_id.into());
            let link = |kind: &str| {
                Some(format!(
                    "https://s.youtube.com/api/stats/{kind}?docid={video_id}"
                ))
            };
            Ok(Tracking {
                playback_url: link("playback"),
                watchtime_url: link("watchtime"),
                visitor_data: None,
            })
        }
        async fn ping(&self, url: Url, _: Option<String>) -> Result<(), Error> {
            self.pings.lock().unwrap().push(url);
            Ok(())
        }
    }

    impl FakeReports {
        /// The `cpn` of every ping of `kind`, in order.
        fn cpns(&self, kind: &str) -> Vec<String> {
            self.pings
                .lock()
                .unwrap()
                .iter()
                .filter(|u| u.path().ends_with(kind))
                .filter_map(|u| u.query_pairs().find(|(k, _)| k == "cpn"))
                .map(|(_, v)| v.into_owned())
                .collect()
        }
        /// Every watch-time ping's `st`, `et` and `state`, in order.
        fn watch_ranges(&self) -> Vec<(f64, f64, String)> {
            self.pings
                .lock()
                .unwrap()
                .iter()
                .filter(|u| u.path().ends_with("watchtime"))
                .map(|u| {
                    let get = |key: &str| {
                        u.query_pairs()
                            .find(|(k, _)| k == key)
                            .map(|(_, v)| v.into_owned())
                            .unwrap_or_default()
                    };
                    (
                        get("st").parse().unwrap(),
                        get("et").parse().unwrap(),
                        get("state"),
                    )
                })
                .collect()
        }
        fn finals(&self) -> usize {
            self.pings
                .lock()
                .unwrap()
                .iter()
                .filter(|u| u.query_pairs().any(|(k, v)| k == "final" && v == "1"))
                .count()
        }
    }

    fn sink(fast: bool) -> (Box<NullSink>, Arc<NullStats>) {
        let sink = if fast {
            NullSink::new()
        } else {
            NullSink::realtime()
        };
        let stats = sink.stats();
        (Box::new(sink), stats)
    }

    /// An engine that hasn't been run, and its handles.
    struct Built {
        engine: Engine,
        cmds: mpsc::Sender<EngineCmd>,
        events: broadcast::Sender<EngineEvent>,
        started: Arc<Mutex<Vec<String>>>,
        stats: Arc<NullStats>,
    }

    /// The engine with its download starter pointed at the test server.
    /// An output with no sound server behind it: every open fails, like `PipeWireSink`'s
    /// when PipeWire can't be reached.
    struct NoOutput;

    impl crate::audio::sink::Sink for NoOutput {
        fn open(&mut self, _: u32, _: u16) -> Result<(), Error> {
            Err(Error::Internal("could not connect to PipeWire".into()))
        }
        fn write(&mut self, _: &[f32]) -> Result<(), Error> {
            Err(Error::Internal("the output is not open".into()))
        }
        fn pause(&mut self, _: bool) {}
        fn flush(&mut self) {}
        fn set_volume(&mut self, _: f32) {}
        fn delay_frames(&self) -> u64 {
            0
        }
    }

    fn engine_for(
        server: &Server,
        resolver: Arc<Fake>,
        source: Arc<FakeSource>,
        fast: bool,
        no_output: bool,
    ) -> Built {
        let (null, stats) = sink(fast);
        let sink: Box<dyn crate::audio::sink::Sink> =
            if no_output { Box::new(NoOutput) } else { null };
        let started = Arc::new(Mutex::new(Vec::new()));
        let base = server.base.clone();
        let log = started.clone();
        let starter: Starter = Box::new(move |stream, relink| {
            log.lock().unwrap().push(stream.video_id.clone());
            // No timeouts: a paused test clock would fire them at once (see fetch's tests).
            TrackBuffer::start_with_test_base(stream, relink, base.clone(), reqwest::Client::new())
        });
        let (engine, cmds, events) =
            Engine::with_starter(resolver, source, AudioPlayer::spawn(sink), starter);
        Built {
            engine,
            cmds,
            events,
            started,
            stats,
        }
    }

    async fn rig(setup: Setup) -> Rig {
        let server = server().await;
        let resolver = Arc::new(Fake {
            base: server.base.clone(),
            delays: setup
                .delays
                .into_iter()
                .map(|(id, ms)| (id.to_string(), Duration::from_millis(ms)))
                .collect(),
            failures: setup
                .failures
                .into_iter()
                .map(|(id, e)| (id.to_string(), e))
                .collect(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        let source = Arc::new(FakeSource {
            pages: setup
                .pages
                .into_iter()
                .map(|(key, ms, answer)| (key, (Duration::from_millis(ms), answer)))
                .collect(),
            statuses: setup
                .statuses
                .into_iter()
                .map(|(id, ms, answer)| (id, (Duration::from_millis(ms), answer)))
                .collect(),
            tabs: setup.tabs.into_iter().collect(),
            ..FakeSource::default()
        });
        let Built {
            mut engine,
            cmds,
            events,
            started,
            stats,
        } = engine_for(
            &server,
            resolver.clone(),
            source.clone(),
            setup.fast,
            setup.no_output,
        );
        if let Some(ms) = setup.fade_ms {
            engine.sleep_fade = Duration::from_millis(ms);
        }
        if let Some(saved) = setup.saved {
            engine.restore(saved);
        }
        if let Some(writer) = setup.writer {
            engine.save_with(writer);
        }
        let reports = Arc::new(FakeReports::default());
        if setup.reports {
            engine.report_with(Reporter::new(reports.clone()));
        }
        let events = events.subscribe();
        let task = tokio::spawn(engine.run());
        Rig {
            cmds,
            events,
            started,
            stats,
            resolver,
            source,
            server,
            task,
            reports,
        }
    }

    impl Rig {
        async fn send(&self, cmd: EngineCmd) {
            self.cmds.send(cmd).await.unwrap();
        }

        async fn play(&self, id: &str) {
            self.send(EngineCmd::Play {
                video_id: Some(id.into()),
                playlist_id: None,
                index: None,
                params: None,
                start_seconds: 0.0,
            })
            .await;
        }

        /// The next event, failing the test after 5 s (not for paused-clock tests).
        async fn next(&mut self) -> EngineEvent {
            tokio::time::timeout(Duration::from_secs(5), self.events.recv())
                .await
                .expect("an event within 5 s")
                .expect("the event channel is open")
        }

        /// Events up to and including the first state of `want`.
        async fn until(&mut self, want: PlayState) -> Vec<EngineEvent> {
            let mut seen = Vec::new();
            loop {
                let e = self.next().await;
                let done = matches!(&e, EngineEvent::State(s) if s.state == want);
                seen.push(e);
                if done {
                    return seen;
                }
            }
        }

        async fn status(&self) -> Status {
            let (tx, rx) = oneshot::channel();
            self.send(EngineCmd::Status(tx)).await;
            rx.await.unwrap()
        }

        fn started(&self) -> Vec<String> {
            self.started.lock().unwrap().clone()
        }

        fn calls(&self) -> Vec<String> {
            self.resolver.calls.lock().unwrap().clone()
        }

        async fn play_list(&self, playlist: &str, index: Option<usize>) {
            self.send(EngineCmd::Play {
                video_id: None,
                playlist_id: Some(playlist.into()),
                index,
                params: None,
                start_seconds: 0.0,
            })
            .await;
        }

        /// Events up to and including the first state of `want` for song `id`.
        async fn until_song(&mut self, id: &str, want: PlayState) -> Vec<EngineEvent> {
            let mut seen = Vec::new();
            loop {
                let e = self.next().await;
                let done = matches!(&e, EngineEvent::State(s)
                    if s.state == want && s.video_id.as_deref() == Some(id));
                seen.push(e);
                if done {
                    return seen;
                }
            }
        }

        /// The next `Queue` event.
        async fn until_queue(&mut self) -> QueueView {
            loop {
                if let EngineEvent::Queue {
                    items,
                    current_id,
                    shuffle,
                    repeat,
                    rev,
                } = self.next().await
                {
                    return QueueView {
                        items,
                        current_id,
                        shuffle,
                        repeat,
                        rev,
                    };
                }
            }
        }

        async fn queue(&self) -> QueueView {
            let (tx, rx) = oneshot::channel();
            self.send(EngineCmd::QueueGet(tx)).await;
            rx.await.unwrap()
        }
    }

    /// An 11-character id of one repeated letter.
    fn vid(c: char) -> String {
        c.to_string().repeat(11)
    }

    /// A queue song with every detail filled, unlike what the resolver says (`meta`).
    fn song(c: char) -> SongItem {
        SongItem {
            video_id: vid(c),
            title: format!("Title {c}"),
            artists: vec!["One".into(), "Two".into()],
            album: Some("Album".into()),
            album_id: format!("MPREb_{c}"),
            thumbnail: Some(format!("https://i.ytimg.com/{c}.jpg")),
            length_seconds: 2,
            playlist_id: None,
            radio: false,
        }
    }

    fn page(songs: &str, continuation: Option<&str>) -> NextPage {
        NextPage {
            items: songs.chars().map(song).collect(),
            continuation: continuation.map(String::from),
            playlist_id: None,
            like: None,
            lyrics_tab: None,
        }
    }

    fn ok(
        key: &str,
        ms: u64,
        songs: &str,
        continuation: Option<&str>,
    ) -> (String, u64, Result<NextPage, Error>) {
        (key.into(), ms, Ok(page(songs, continuation)))
    }

    fn radio_of(c: char) -> String {
        format!("RDAMVM{}", vid(c))
    }

    fn errors(events: &[EngineEvent]) -> Vec<&'static str> {
        events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::Error { code, .. } => Some(*code),
                _ => None,
            })
            .collect()
    }

    fn id_of(q: &QueueView, c: char) -> u64 {
        q.items
            .iter()
            .find(|i| i.song.video_id == vid(c))
            .unwrap()
            .id
    }

    fn states(events: &[EngineEvent]) -> Vec<Status> {
        events
            .iter()
            .filter_map(|e| match e {
                EngineEvent::State(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn no_errors(events: &[EngineEvent]) {
        for e in events {
            assert!(!matches!(e, EngineEvent::Error { .. }), "unexpected {e:?}");
        }
    }

    /// Waits up to 3 s of real time for `f` to hold.
    async fn eventually(what: &str, f: impl Fn() -> bool) {
        let t = std::time::Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(3), "{what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_restarted_output_plays_the_song_again_once_where_it_was() {
        let mut r = rig(Setup::default()).await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Playing).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Where the song was just before the restart, and how long it could go on after it.
        // The clock starts before the status call (its reply takes time too, and in a release
        // build that time is the whole window), and ends when the replay is seen.
        let clock = std::time::Instant::now();
        let before = r.status().await.position;
        r.stats.lose_output();
        let seen = r.until(PlayState::Playing).await;
        let window = clock.elapsed().as_secs_f64();
        // The restart is reported, then the same song plays again from where it was.
        let errors: Vec<_> = seen
            .iter()
            .filter_map(|e| match e {
                EngineEvent::Error { code, message } => Some((*code, message.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            errors,
            [(
                "internal",
                "internal error: the audio output restarted".into()
            )]
        );
        let states = states(&seen);
        let mut kinds: Vec<_> = states.iter().map(|s| s.state).collect();
        // A play reports Buffering twice: when asked, and again with the song's details.
        kinds.dedup();
        assert_eq!(
            kinds,
            [PlayState::Stopped, PlayState::Buffering, PlayState::Playing]
        );
        // The replay starts where the song was when the output went: not before the last
        // position seen, and no further than the real time that passed since (no fixed window,
        // so a slow test machine can't fail it). The position only moves once per written
        // packet (20 ms), so the one read may be that much behind the song: one packet of room.
        let at = states[1].position;
        const PACKET_SECS: f64 = 0.02;
        assert!(before > 0.0, "the song played before the restart");
        assert!(
            at >= before && at <= before + window + PACKET_SECS,
            "restarted at {at}, was at {before}, {window} s later"
        );
        assert_eq!(r.started(), ["AAAAAAAAAAA", "AAAAAAAAAAA"]);

        // Once per play: a second restart in the same song is only reported.
        r.stats.lose_output();
        let seen = r.until(PlayState::Stopped).await;
        assert!(seen.iter().any(|e| matches!(
            e,
            EngineEvent::Error {
                code: "internal",
                ..
            }
        )));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(r.started().len(), 2, "no second retry");
        assert_eq!(r.status().await.state, PlayState::Stopped);

        // A new play is a new song: its own restart gets its own retry.
        r.play("BBBBBBBBBBB").await;
        r.until(PlayState::Playing).await;
        r.stats.lose_output();
        r.until(PlayState::Stopped).await;
        r.until(PlayState::Playing).await;
        assert_eq!(r.started().len(), 4);
    }

    #[tokio::test]
    async fn an_output_restart_keeps_the_plays_report_and_a_replay_gets_a_new_one() {
        let mut r = rig(Setup {
            reports: true,
            ..Setup::default()
        })
        .await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Playing).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        r.stats.lose_output();
        r.until(PlayState::Stopped).await;
        r.until(PlayState::Playing).await;
        // Played to its end after the restart: one play, one report.
        r.until(PlayState::Stopped).await;
        eventually("the end ping", || r.reports.finals() == 1).await;
        assert_eq!(*r.reports.tracked.lock().unwrap(), ["AAAAAAAAAAA"]);
        let first = r.reports.cpns("playback");
        assert_eq!(first.len(), 1);
        assert!(r.reports.cpns("watchtime").iter().all(|c| *c == first[0]));
        // The watch ranges join up across the restart: the range open when the output went
        // was closed there (as a pause), and the replay's range starts where it left off, so
        // no play time is lost.
        let ranges = r.reports.watch_ranges();
        assert!(
            ranges
                .iter()
                .any(|(st, et, state)| state == "paused" && *et > *st),
            "{ranges:?}"
        );
        for pair in ranges.windows(2) {
            assert!((pair[1].0 - pair[0].1).abs() < 0.1, "{ranges:?}");
        }
        let played: f64 = ranges.iter().map(|(st, et, _)| et - st).sum();
        assert!(played > 1.8, "{played} s of a 2 s song: {ranges:?}");

        // Played again after its end: a new play, with a new cpn.
        r.send(EngineCmd::Play {
            video_id: None,
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        })
        .await;
        r.until(PlayState::Playing).await;
        eventually("the second playback ping", || {
            r.reports.cpns("playback").len() == 2
        })
        .await;
        let both = r.reports.cpns("playback");
        assert_ne!(both[0], both[1]);
    }

    #[tokio::test]
    async fn a_song_skipped_while_buffering_is_never_reported() {
        let mut r = rig(Setup {
            reports: true,
            delays: vec![("AAAAAAAAAAA", 300)],
            ..Setup::default()
        })
        .await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Buffering).await;
        r.play("BBBBBBBBBBB").await;
        r.until_song("BBBBBBBBBBB", PlayState::Playing).await;
        eventually("B's playback ping", || {
            r.reports.cpns("playback").len() == 1
        })
        .await;
        assert_eq!(*r.reports.tracked.lock().unwrap(), ["BBBBBBBBBBB"]);
    }

    #[tokio::test]
    async fn a_restart_while_paused_reloads_the_song_paused_where_it_was() {
        let mut r = rig(Setup::default()).await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Playing).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        r.send(EngineCmd::Pause).await;
        r.until(PlayState::Paused).await;
        let before = r.status().await.position;
        r.stats.lose_output();
        // Reported at once, without a play, then the song is loaded again, still paused.
        let seen = r.until(PlayState::Paused).await;
        assert!(
            seen.iter().any(|e| matches!(
                e,
                EngineEvent::Error {
                    code: "internal",
                    ..
                }
            )),
            "{seen:?}"
        );
        let status = r.status().await;
        assert_eq!(status.state, PlayState::Paused);
        // The audio thread's own paused position: the engine's figure from the moment it sent
        // the pause can be a packet (20 ms) behind it.
        assert!(
            (status.position - before).abs() < 0.1,
            "reloaded at {}, paused at {before}",
            status.position
        );
        eventually("the song is downloaded again", || r.started().len() == 2).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        while let Ok(e) = r.events.try_recv() {
            assert!(
                !matches!(&e, EngineEvent::State(s) if s.state == PlayState::Playing),
                "a paused song must not start by itself"
            );
        }
        assert!(r.stats.paused(), "the output stays paused");
        // A play resumes it from there.
        r.send(EngineCmd::Toggle).await;
        r.until(PlayState::Playing).await;
    }

    #[tokio::test]
    async fn an_output_that_cannot_open_is_an_error_on_the_first_play() {
        // Found live with PipeWire unreachable: the first play stayed `buffering` for ever,
        // and only the second reported the error.
        let mut r = rig(Setup {
            no_output: true,
            ..Setup::default()
        })
        .await;
        for _ in 0..2 {
            r.play("AAAAAAAAAAA").await;
            let seen = r.until(PlayState::Stopped).await;
            assert!(
                seen.iter().any(|e| matches!(
                    e,
                    EngineEvent::Error {
                        code: "internal",
                        ..
                    }
                )),
                "{seen:?}"
            );
        }
    }

    #[tokio::test]
    async fn play_emits_buffering_then_playing() {
        let mut r = rig(Setup::default()).await;
        r.play("AAAAAAAAAAA").await;
        let seen = r.until(PlayState::Playing).await;
        no_errors(&seen);
        let states = states(&seen);
        let first = &states[0];
        assert_eq!(first.state, PlayState::Buffering);
        assert_eq!(first.video_id.as_deref(), Some("AAAAAAAAAAA"));
        assert_eq!(first.position, 0.0);
        let last = states.last().unwrap();
        assert_eq!(last.meta, Some(meta("AAAAAAAAAAA")));
        assert_eq!(r.started(), ["AAAAAAAAAAA"]);
        assert_eq!(r.status().await.state, PlayState::Playing);
        eventually("the sink is written to", || r.stats.frames() > 0).await;
    }

    #[tokio::test]
    async fn latest_play_wins() {
        let mut r = rig(Setup {
            delays: vec![("AAAAAAAAAAA", 500)],
            ..Setup::default()
        })
        .await;
        r.play("AAAAAAAAAAA").await;
        // A's resolve is under way (and will take 500 ms) when B is picked.
        let resolver = r.resolver.clone();
        eventually("A is being resolved", || {
            resolver
                .calls
                .lock()
                .unwrap()
                .contains(&"AAAAAAAAAAA".into())
        })
        .await;
        r.play("BBBBBBBBBBB").await;
        let mut seen = r.until(PlayState::Playing).await;
        assert_eq!(r.status().await.video_id.as_deref(), Some("BBBBBBBBBBB"));
        // Past the moment A's resolve would have come back.
        tokio::time::sleep(Duration::from_millis(700)).await;
        while let Ok(e) = r.events.try_recv() {
            seen.push(e);
        }
        no_errors(&seen);
        assert_eq!(r.started(), ["BBBBBBBBBBB"], "only B was loaded");
        let status = r.status().await;
        assert_eq!(status.video_id.as_deref(), Some("BBBBBBBBBBB"));
        assert_eq!(status.state, PlayState::Playing);
        // After B's first state, nothing about A.
        let states = states(&seen);
        let b = states
            .iter()
            .position(|s| s.video_id.as_deref() == Some("BBBBBBBBBBB"))
            .unwrap();
        assert!(
            states[b..]
                .iter()
                .all(|s| s.video_id.as_deref() == Some("BBBBBBBBBBB")),
            "{states:?}"
        );
    }

    #[tokio::test]
    async fn no_session_reports_signed_out() {
        let mut r = rig(Setup {
            failures: vec![("AAAAAAAAAAA", Error::SignedOut)],
            ..Setup::default()
        })
        .await;
        r.play("AAAAAAAAAAA").await;
        let seen = r.until(PlayState::Stopped).await;
        assert!(
            seen.contains(&EngineEvent::Error {
                code: "signed_out",
                message: "signed out".into()
            }),
            "{seen:?}"
        );
        assert_eq!(r.status().await.state, PlayState::Stopped);
        assert!(r.started().is_empty());
    }

    #[tokio::test]
    async fn toggle_pauses_and_resumes() {
        let mut r = rig(Setup::default()).await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Playing).await;
        r.send(EngineCmd::Toggle).await;
        let s = states(&r.until(PlayState::Paused).await);
        assert_eq!(s.last().unwrap().video_id.as_deref(), Some("AAAAAAAAAAA"));
        eventually("the output pauses", || r.stats.paused()).await;
        assert_eq!(r.status().await.state, PlayState::Paused);
        r.send(EngineCmd::Toggle).await;
        r.until(PlayState::Playing).await;
        eventually("the output resumes", || !r.stats.paused()).await;
        assert_eq!(r.status().await.state, PlayState::Playing);
    }

    #[tokio::test]
    async fn seek_emits_position() {
        let mut r = rig(Setup::default()).await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Playing).await;
        r.send(EngineCmd::Seek(1.0)).await;
        loop {
            if let EngineEvent::Position { seconds, .. } = r.next().await {
                assert_eq!(seconds, 1.0);
                break;
            }
        }
        // The audio thread lands on the seek point (to within a packet).
        tokio::time::sleep(Duration::from_millis(50)).await;
        let at = r.status().await.position;
        assert!((0.95..1.5).contains(&at), "{at}");
    }

    /// Fires the receiver after `after` of real time, unless the returned guard is dropped
    /// first (which also ends its thread). Uses no tokio timer, so a paused clock can't skip
    /// it.
    fn watchdog(after: Duration) -> (std::sync::mpsc::Sender<()>, oneshot::Receiver<()>) {
        let (guard, stop) = std::sync::mpsc::channel::<()>();
        let (tx, rx) = oneshot::channel();
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = stop.recv_timeout(after) {
                let _ = tx.send(());
            }
        });
        (guard, rx)
    }

    #[tokio::test]
    async fn seek_near_the_end_reports_length_minus_one() {
        let server = server().await;
        let fake = Arc::new(Fake {
            base: server.base.clone(),
            delays: HashMap::new(),
            failures: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        let Built {
            mut engine, events, ..
        } = engine_for(&server, fake.clone(), Arc::default(), true, false);
        let mut rx = events.subscribe();
        engine.handle(EngineCmd::Play {
            video_id: Some("AAAAAAAAAAA".into()),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        // A 318 s song, loaded (not yet started, so the status shows the engine's own
        // position rather than the audio thread's on the 2 s fixture).
        let mut stream = fake.stream("AAAAAAAAAAA");
        stream.meta.length_seconds = 318;
        engine.on_resolved(Resolved {
            generation: engine.generation,
            result: Ok(stream),
        });
        while rx.try_recv().is_ok() {}
        // The decoder lands at most 1 s before the end; the report must say the same. (At or
        // past the end, a seek is a `Next`: `seek_past_end_acts_like_next`.)
        engine.handle(EngineCmd::Seek(317.5));
        assert_eq!(
            rx.try_recv().unwrap(),
            EngineEvent::Position {
                seconds: 317.0,
                seeked: true
            }
        );
        assert!((engine.snapshot().position - 317.0).abs() < 1e-9);
        // Below zero still clamps to the start.
        engine.handle(EngineCmd::Seek(-5.0));
        assert_eq!(
            rx.try_recv().unwrap(),
            EngineEvent::Position {
                seconds: 0.0,
                seeked: true
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn position_ticks_each_second_only_while_playing() {
        // No tokio timeouts in here: tokio would skip a paused clock straight to them while
        // the audio thread (real time) does its work. A watchdog on real time stands in.
        let mut r = rig(Setup::default()).await;
        let (_dog, mut bark) = watchdog(Duration::from_secs(30));
        let mut next = async |r: &mut Rig| {
            tokio::select! {
                e = r.events.recv() => e.unwrap(),
                _ = &mut bark => panic!("no event within 30 s of real time"),
            }
        };
        r.play("AAAAAAAAAAA").await;
        loop {
            if let EngineEvent::State(s) = next(&mut r).await
                && s.state == PlayState::Playing
            {
                break;
            }
        }
        let t0 = Instant::now();
        for n in 1..=3 {
            let e = next(&mut r).await;
            assert!(matches!(e, EngineEvent::Position { .. }), "{e:?}");
            assert_eq!(t0.elapsed(), Duration::from_secs(n), "tick {n}");
        }
        r.send(EngineCmd::Pause).await;
        loop {
            match next(&mut r).await {
                EngineEvent::State(s) if s.state == PlayState::Paused => break,
                EngineEvent::Position { .. } => {}
                e => panic!("{e:?}"),
            }
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(
            matches!(
                r.events.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "no events while paused"
        );
        r.send(EngineCmd::Toggle).await;
        loop {
            if let EngineEvent::State(s) = next(&mut r).await
                && s.state == PlayState::Playing
            {
                break;
            }
        }
        let t1 = Instant::now();
        let e = next(&mut r).await;
        assert!(matches!(e, EngineEvent::Position { .. }), "{e:?}");
        assert_eq!(t1.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_new_play_is_not_held_by_a_stalled_open() {
        let mut r = rig(Setup::default()).await;
        r.play(STALL).await;
        let paths = r.server.paths.clone();
        eventually("the stalled request arrives", || {
            paths.lock().unwrap().iter().any(|p| p == "/stall")
        })
        .await;
        // The audio thread is now blocked opening a track whose bytes never come.
        tokio::time::sleep(Duration::from_millis(50)).await;
        r.play("BBBBBBBBBBB").await;
        let seen = r.until(PlayState::Playing).await;
        no_errors(&seen);
        assert_eq!(r.status().await.video_id.as_deref(), Some("BBBBBBBBBBB"));
    }

    #[tokio::test]
    async fn pause_while_buffering_loads_paused() {
        let mut r = rig(Setup {
            delays: vec![("AAAAAAAAAAA", 200)],
            ..Setup::default()
        })
        .await;
        r.play("AAAAAAAAAAA").await;
        r.send(EngineCmd::Pause).await;
        r.until(PlayState::Paused).await;
        // The resolve finishes: the song is loaded, with its details, but stays paused.
        let s = loop {
            if let EngineEvent::State(s) = r.next().await
                && s.meta.is_some()
            {
                break s;
            }
        };
        assert_eq!(s.state, PlayState::Paused);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(r.stats.frames(), 0, "nothing played");
        assert_eq!(r.started(), ["AAAAAAAAAAA"]);
        r.send(EngineCmd::Toggle).await;
        r.until(PlayState::Playing).await;
        eventually("it plays", || r.stats.frames() > 0).await;
    }

    #[tokio::test]
    async fn the_end_stops_but_keeps_the_song_and_play_replays_it() {
        let mut r = rig(Setup {
            fast: true,
            ..Setup::default()
        })
        .await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Playing).await;
        let s = states(&r.until(PlayState::Stopped).await);
        let end = s.last().unwrap();
        assert_eq!(end.video_id.as_deref(), Some("AAAAAAAAAAA"));
        assert_eq!(end.meta, Some(meta("AAAAAAAAAAA")));
        assert!(end.position > 1.5, "{}", end.position);
        r.send(EngineCmd::Play {
            video_id: None,
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        })
        .await;
        let s = states(&r.until(PlayState::Playing).await);
        assert_eq!(s[0].state, PlayState::Buffering);
        assert_eq!(s[0].video_id.as_deref(), Some("AAAAAAAAAAA"));
        assert_eq!(r.started(), ["AAAAAAAAAAA", "AAAAAAAAAAA"]);
    }

    #[tokio::test]
    async fn a_mixer_volume_change_reaches_the_status() {
        let mut r = rig(Setup::default()).await;
        r.send(EngineCmd::Volume(0.5)).await;
        eventually("the output volume", || r.stats.volume() == 0.5).await;
        // The user turns the stream down in a mixer: the status (and so MPRIS and the
        // widgets) follow, and it is saved like a change of ours.
        r.stats.mixer_volume(0.3);
        loop {
            if let EngineEvent::State(s) = r.next().await
                && s.volume == 0.3
            {
                break;
            }
        }
        assert_eq!(r.status().await.volume, 0.3);
        // Not sent back to the output: the output already has it (no loop).
        assert_eq!(r.stats.volume_sets(), 1);
    }

    #[tokio::test]
    async fn volume_is_clamped_and_reported() {
        let mut r = rig(Setup::default()).await;
        r.send(EngineCmd::Volume(0.5)).await;
        let EngineEvent::State(s) = r.next().await else {
            panic!("wanted a state")
        };
        assert_eq!(s.volume, 0.5);
        eventually("the output volume", || r.stats.volume() == 0.5).await;
        r.send(EngineCmd::Volume(7.0)).await;
        let EngineEvent::State(s) = r.next().await else {
            panic!("wanted a state")
        };
        assert_eq!(s.volume, 1.0);
        assert_eq!(r.status().await.volume, 1.0);
    }

    #[tokio::test]
    async fn quit_ends_the_engine() {
        let r = rig(Setup::default()).await;
        r.play("AAAAAAAAAAA").await;
        r.send(EngineCmd::Quit).await;
        tokio::time::timeout(Duration::from_secs(5), r.task)
            .await
            .expect("the engine stops within 5 s")
            .unwrap();
    }

    #[tokio::test]
    async fn stale_resolve_result_is_dropped() {
        let server = server().await;
        let fake = Arc::new(Fake {
            base: server.base.clone(),
            delays: HashMap::new(),
            failures: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        let Built {
            mut engine,
            events,
            started,
            ..
        } = engine_for(&server, fake.clone(), Arc::default(), true, false);
        let mut rx = events.subscribe();
        engine.handle(EngineCmd::Play {
            video_id: Some("AAAAAAAAAAA".into()),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        engine.handle(EngineCmd::Play {
            video_id: Some("BBBBBBBBBBB".into()),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        while rx.try_recv().is_ok() {}
        // A's answer, arriving late, after B was asked for.
        engine.on_resolved(Resolved {
            generation: engine.generation - 1,
            result: Ok(fake.stream("AAAAAAAAAAA")),
        });
        assert!(started.lock().unwrap().is_empty());
        assert_eq!(engine.status.video_id.as_deref(), Some("BBBBBBBBBBB"));
        assert_eq!(engine.status.state, PlayState::Buffering);
        assert!(rx.try_recv().is_err(), "nothing reported");
    }

    #[tokio::test]
    async fn an_earlier_tracks_events_are_dropped() {
        let server = server().await;
        let fake = Arc::new(Fake {
            base: server.base.clone(),
            delays: HashMap::new(),
            failures: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        let Built { mut engine, .. } =
            engine_for(&server, fake.clone(), Arc::default(), true, false);
        // A was loaded and started; B is picked and loaded.
        engine.handle(EngineCmd::Play {
            video_id: Some("AAAAAAAAAAA".into()),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        engine.on_resolved(Resolved {
            generation: engine.generation,
            result: Ok(fake.stream("AAAAAAAAAAA")),
        });
        engine.on_audio(AudioEvent::Loading);
        engine.on_audio(AudioEvent::Started);
        assert_eq!(engine.status.state, PlayState::Playing);
        engine.handle(EngineCmd::Play {
            video_id: Some("BBBBBBBBBBB".into()),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        // A's end, sent before the audio thread took B's load: B is still resolving.
        engine.on_audio(AudioEvent::Ended);
        assert_eq!(engine.status.state, PlayState::Buffering);
        engine.on_resolved(Resolved {
            generation: engine.generation,
            result: Ok(fake.stream("BBBBBBBBBBB")),
        });
        // A's error, sent before the audio thread took B's load: B is loaded now.
        engine.on_audio(AudioEvent::Error(Error::StreamFailed("x".into())));
        assert_eq!(engine.status.state, PlayState::Buffering);
        engine.on_audio(AudioEvent::Loading);
        engine.on_audio(AudioEvent::Started);
        assert_eq!(engine.status.state, PlayState::Playing);
        assert_eq!(engine.status.video_id.as_deref(), Some("BBBBBBBBBBB"));
        // B's radio answer ("no queue") arrives: the queue has nothing after B.
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(p) = engine.pages_rx.try_recv() {
            engine.on_page(p);
        }
        // B's own end counts.
        engine.on_audio(AudioEvent::Ended);
        assert_eq!(engine.status.state, PlayState::Stopped);
    }

    /// A failed song or a lost audio output leaves one journal line (it left none before: "0
    /// losses" only meant "not logged"), with the error's code and nothing else.
    #[test]
    fn a_failed_song_is_logged_by_code_only() {
        let link = "https://rr1---sn-test.googlevideo.com/videoplayback?sig=SECRET&title=Some+Song";
        let line = failure_log("playback stopped", &Error::StreamFailed(link.into()));
        assert_eq!(line, "ytmfast: playback stopped (stream_failed)");
        let line = failure_log(
            "a song could not be played, skipping it",
            &Error::OutputRestarted,
        );
        assert_eq!(
            line,
            "ytmfast: a song could not be played, skipping it (internal)"
        );
        for secret in ["SECRET", "googlevideo", "Some"] {
            assert!(!failure_log("x", &Error::Unavailable(link.into())).contains(secret));
        }
    }

    /// A state file that can't be written (a full disk, a read-only folder) is told to the
    /// clients ONCE per run of failures, not once per save (and not in silence, as before: the
    /// queue just stopped persisting); a save that works again re-arms the notice.
    #[tokio::test(start_paused = true)]
    async fn failing_saves_are_told_to_the_clients_once() {
        let works = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = works.clone();
        let writer = Writer::with(Box::new(move |_| {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(())
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
            }
        }));
        let mut r = rig(Setup {
            writer: Some(writer),
            ..Setup::default()
        })
        .await;
        let (_dog, mut bark) = watchdog(Duration::from_secs(30));
        r.play("AAAAAAAAAAA").await;
        // The play's own save fails, and its notice can come before the song is playing.
        let mut early = 0;
        loop {
            match next_real(&mut r, &mut bark).await {
                EngineEvent::State(s) if s.state == PlayState::Playing => break,
                EngineEvent::Error { .. } => early += 1,
                _ => {}
            }
        }
        // Takes `n` more saves (a volume change each, past the debounce), then counts the
        // save notices the clients got since the last count.
        async fn more_saves(r: &mut Rig, n: u32) -> usize {
            for i in 0..n {
                r.send(EngineCmd::Volume(0.2 + 0.1 * i as f32)).await;
                tokio::time::sleep(SAVE_DEBOUNCE + Duration::from_millis(100)).await;
                // The writer is a real thread: let it fail and the engine hear of it.
                for _ in 0..4 {
                    std::thread::sleep(Duration::from_millis(25));
                    r.status().await;
                }
            }
            let mut notices = 0;
            while let Ok(e) = r.events.try_recv() {
                if let EngineEvent::Error { code, message } = e {
                    assert_eq!(code, "internal");
                    assert!(message.contains("play state"), "{message}");
                    notices += 1;
                }
            }
            notices
        }
        let told = early + more_saves(&mut r, 4).await;
        assert_eq!(told, 1, "one notice for five failed saves");
        // Saves work again: no notice, and the next run of failures gets its own.
        works.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(more_saves(&mut r, 2).await, 0);
        works.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            more_saves(&mut r, 3).await,
            1,
            "a new run of failures is told again"
        );
    }

    /// Asking for the queue again with no change between hands back the same items (shared,
    /// not copied again: a `queue.get` loop used to copy a 1,000-song queue each time); a
    /// change makes a new copy.
    #[tokio::test]
    async fn the_queue_view_is_built_once_per_revision() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", Some(0)).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        let a = r.queue().await;
        let b = r.queue().await;
        assert!(
            Arc::ptr_eq(&a.items, &b.items),
            "copied again with no change"
        );
        assert_eq!(a, b);
        r.send(EngineCmd::QueueAdd {
            added: oneshot::channel().0,
            songs: vec![song('D')],
            at: AddAt::End,
        })
        .await;
        let c = r.queue().await;
        assert!(!Arc::ptr_eq(&a.items, &c.items));
        assert_eq!(c.items.len(), 4);
        assert!(c.rev > a.rev);
    }

    /// A queue song is resolved with the title and artist its queue item holds, so the resolve
    /// does not ask oEmbed for them; a song played by a bare id has none to give.
    #[tokio::test]
    async fn a_queue_song_is_resolved_with_the_details_the_queue_holds() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", Some(1)).await;
        r.until_song(&vid('B'), PlayState::Playing).await;
        let known = r.resolver.known.lock().unwrap().clone();
        let b = known.iter().find(|(id, _)| *id == vid('B')).unwrap();
        assert_eq!(b.1, Some(("Title B".into(), "One, Two".into())));
        r.play("ZZZZZZZZZZZ").await;
        r.until_song("ZZZZZZZZZZZ", PlayState::Playing).await;
        let known = r.resolver.known.lock().unwrap().clone();
        let z = known.iter().find(|(id, _)| id == "ZZZZZZZZZZZ").unwrap();
        assert_eq!(z.1, None);
    }

    #[tokio::test]
    async fn play_playlist_fills_queue_and_plays_index() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", Some(1)).await;
        let seen = r.until_song(&vid('B'), PlayState::Playing).await;
        no_errors(&seen);
        // A playlist is asked for by its id alone (with a video id, YouTube sends one song).
        assert_eq!(
            r.source.requests()[0],
            NextRequest {
                playlist_id: Some("PLlist".into()),
                ..NextRequest::default()
            }
        );
        let q = r.queue().await;
        let ids: Vec<_> = q.items.iter().map(|i| i.song.video_id.clone()).collect();
        assert_eq!(ids, [vid('A'), vid('B'), vid('C')]);
        assert_eq!(q.current_id, Some(id_of(&q, 'B')));
        let status = r.status().await;
        assert_eq!(status.queue_id, Some(id_of(&q, 'B')));
        assert_eq!(status.album.as_deref(), Some("Album"));
        // Ruling P15: the album's browse id comes with it, from the same queue item.
        assert_eq!(status.album_id, "MPREb_B");
        // B plays first; C (the 2 s song's next) may be preloaded already.
        assert_eq!(r.started()[0], vid('B'));
        assert!(!r.started().contains(&vid('A')));
    }

    /// A row's endpoint as a play (step 3): the cases of `EngineCmd::play_endpoint`.
    #[test]
    fn play_endpoint_maps_each_kind() {
        use crate::browse::{WatchEndpoint, WatchPlaylistEndpoint};
        let play = |e| match EngineCmd::play_endpoint(e) {
            Some(EngineCmd::Play {
                video_id,
                playlist_id,
                index,
                params,
                start_seconds,
            }) => (video_id, playlist_id, index, params, start_seconds),
            other => panic!("{other:?}"),
        };
        let s = |v: &str| Some(v.to_string());
        // A list's row: the list at that song, with its params and index.
        assert_eq!(
            play(Endpoint::Watch(WatchEndpoint {
                video_id: s("AAAAAAAAAAA"),
                playlist_id: s("PLlist"),
                index: Some(4),
                params: s("pp"),
            })),
            (s("AAAAAAAAAAA"), s("PLlist"), Some(4), s("pp"), 0.0)
        );
        // A lone song: its radio, as a play by id; its params are not a list's.
        assert_eq!(
            play(Endpoint::Watch(WatchEndpoint {
                video_id: s("AAAAAAAAAAA"),
                index: Some(4),
                params: s("wAEB"),
                ..WatchEndpoint::default()
            })),
            (s("AAAAAAAAAAA"), None, None, None, 0.0)
        );
        assert_eq!(
            play(Endpoint::WatchPlaylist(WatchPlaylistEndpoint {
                playlist_id: "RDAOartist".into(),
                params: s("shuffle"),
            })),
            (None, s("RDAOartist"), None, s("shuffle"), 0.0)
        );
        // Neither id: not a play (it would resume whatever is loaded).
        assert!(EngineCmd::play_endpoint(Endpoint::Watch(WatchEndpoint::default())).is_none());
    }

    /// A list's row plays the list at its song, and the endpoint's params go with the list's
    /// `next` request.
    #[tokio::test]
    async fn play_watch_endpoint_with_playlist_plays_at_song() {
        use crate::browse::WatchEndpoint;
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            ..Setup::default()
        })
        .await;
        let cmd = EngineCmd::play_endpoint(Endpoint::Watch(WatchEndpoint {
            video_id: Some(vid('B')),
            playlist_id: Some("PLlist".into()),
            params: Some("8gECGAE%3D".into()),
            ..WatchEndpoint::default()
        }))
        .unwrap();
        r.send(cmd).await;
        let seen = r.until_song(&vid('B'), PlayState::Playing).await;
        no_errors(&seen);
        assert_eq!(
            r.source.requests()[0],
            NextRequest {
                playlist_id: Some("PLlist".into()),
                params: Some("8gECGAE%3D".into()),
                ..NextRequest::default()
            }
        );
        // The list lands around the song already playing: B stays current.
        let deadline = Instant::now() + Duration::from_secs(5);
        let q = loop {
            let q = r.queue().await;
            if q.items.len() == 3 || Instant::now() > deadline {
                break q;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let ids: Vec<_> = q.items.iter().map(|i| i.song.video_id.clone()).collect();
        assert_eq!(ids, [vid('A'), vid('B'), vid('C')]);
        assert_eq!(q.current_id, Some(id_of(&q, 'B')));
        assert_eq!(r.started()[0], vid('B'));
    }

    /// Ruling P7: a play sent late (a `playPage` whose page was loading) never overrides a
    /// command that picked what plays after it was decided on.
    #[tokio::test]
    async fn a_late_play_never_overrides_a_newer_one() {
        let mut r = rig(Setup::default()).await;
        let epoch = |r: &Rig| {
            let (tx, rx) = oneshot::channel();
            let cmds = r.cmds.clone();
            async move {
                cmds.send(EngineCmd::PlayEpoch(tx)).await.unwrap();
                rx.await.unwrap()
            }
        };
        let late = |epoch: u64, id: char| {
            let (played, rx) = oneshot::channel();
            let cmd = EngineCmd::PlayIfLatest {
                epoch,
                play: Box::new(EngineCmd::Play {
                    video_id: Some(vid(id)),
                    playlist_id: None,
                    index: None,
                    params: None,
                    start_seconds: 0.0,
                }),
                played,
            };
            (cmd, rx)
        };
        let before = epoch(&r).await;
        // The user plays A while the page loads: the page's B is dropped.
        r.play(&vid('A')).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        let (cmd, played) = late(before, 'B');
        r.send(cmd).await;
        assert!(!played.await.unwrap());
        assert_eq!(r.status().await.video_id, Some(vid('A')));
        // Nothing came in between: it plays.
        let now = epoch(&r).await;
        let (cmd, played) = late(now, 'B');
        r.send(cmd).await;
        assert!(played.await.unwrap());
        r.until_song(&vid('B'), PlayState::Playing).await;

        // What counts: commands that pick what plays. Not pause, seek, volume or a queue add.
        let start = epoch(&r).await;
        r.send(EngineCmd::Pause).await;
        r.send(EngineCmd::Seek(1.0)).await;
        r.send(EngineCmd::Volume(0.5)).await;
        r.send(EngineCmd::Shuffle(true)).await;
        assert_eq!(epoch(&r).await, start);
        r.send(EngineCmd::Next).await;
        r.send(EngineCmd::Previous).await;
        r.send(EngineCmd::QueueJump(u64::MAX)).await;
        assert_eq!(epoch(&r).await, start + 3);
        // Only a play goes in that way.
        let (played, rx) = oneshot::channel();
        r.send(EngineCmd::PlayIfLatest {
            epoch: start + 3,
            play: Box::new(EngineCmd::Pause),
            played,
        })
        .await;
        assert!(!rx.await.unwrap());
    }

    /// Rulings P7 and P9: what starts something from Stopped picks what plays (a Toggle, or a
    /// `play` with no id); the same commands while a song is loaded only pause or resume it,
    /// which leaves a `playPage` on its way free to play.
    #[tokio::test]
    async fn the_play_epoch_counts_starts_not_resumes() {
        let mut r = rig(Setup::default()).await;
        let epoch = |r: &Rig| {
            let (tx, rx) = oneshot::channel();
            let cmds = r.cmds.clone();
            async move {
                cmds.send(EngineCmd::PlayEpoch(tx)).await.unwrap();
                rx.await.unwrap()
            }
        };
        let resume = || EngineCmd::Play {
            video_id: None,
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        };
        // A Toggle from Stopped starts something (here Liked songs): it counts.
        assert_eq!(r.status().await.state, PlayState::Stopped);
        let start = epoch(&r).await;
        r.send(EngineCmd::Toggle).await;
        assert_eq!(epoch(&r).await, start + 1);

        r.play("AAAAAAAAAAA").await;
        r.until_song("AAAAAAAAAAA", PlayState::Playing).await;
        let playing = epoch(&r).await;
        // Pausing and resuming, by Toggle or by a `play` with no id: none count.
        r.send(EngineCmd::Toggle).await;
        r.until(PlayState::Paused).await;
        r.send(resume()).await;
        r.until(PlayState::Playing).await;
        r.send(EngineCmd::Pause).await;
        r.until(PlayState::Paused).await;
        r.send(EngineCmd::Toggle).await;
        r.until(PlayState::Playing).await;
        r.send(resume()).await;
        assert_eq!(epoch(&r).await, playing);

        // Once the song ended, a `play` with no id plays it again: it counts.
        r.until(PlayState::Stopped).await;
        r.send(resume()).await;
        assert_eq!(epoch(&r).await, playing + 1);
    }

    /// A seek at or past the end acts like `Next`, and removing the current song plays the next
    /// one: both change what plays, so both count for the play epoch, and a `playPage` still
    /// loading no longer overrides them. A seek within the song, removing another song, or a
    /// seek past the end with nothing loaded (it does nothing) don't count.
    #[tokio::test]
    async fn a_seek_past_the_end_and_removing_the_current_song_count_as_picks() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABCD", None)],
            ..Setup::default()
        })
        .await;
        let epoch = |r: &Rig| {
            let (tx, rx) = oneshot::channel();
            let cmds = r.cmds.clone();
            async move {
                cmds.send(EngineCmd::PlayEpoch(tx)).await.unwrap();
                rx.await.unwrap()
            }
        };
        // Stopped, nothing loaded: a seek does nothing, so it picks nothing.
        let start = epoch(&r).await;
        r.send(EngineCmd::Seek(500.0)).await;
        assert_eq!(epoch(&r).await, start);

        r.play_list("PLlist", None).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        let playing = epoch(&r).await;
        // Within the 2 s song: no.
        r.send(EngineCmd::Seek(0.5)).await;
        assert_eq!(epoch(&r).await, playing);
        // At its end: it plays B, so it counts.
        r.send(EngineCmd::Seek(2.0)).await;
        r.until_song(&vid('B'), PlayState::Playing).await;
        assert_eq!(epoch(&r).await, playing + 1);

        // Removing a song that isn't playing: no.
        let q = r.queue().await;
        r.send(EngineCmd::QueueRemove(id_of(&q, 'D'))).await;
        assert_eq!(epoch(&r).await, playing + 1);
        // Removing the one playing: C takes its place, so it counts.
        r.send(EngineCmd::QueueRemove(id_of(&q, 'B'))).await;
        r.until_song(&vid('C'), PlayState::Playing).await;
        assert_eq!(epoch(&r).await, playing + 2);
    }

    /// An artist's shuffle button: the list with its params, which reach `next`.
    #[tokio::test]
    async fn play_with_params_reaches_next_request() {
        let mut r = rig(Setup {
            pages: vec![ok("RDAOartist", 0, "AB", None)],
            ..Setup::default()
        })
        .await;
        r.send(EngineCmd::Play {
            video_id: None,
            playlist_id: Some("RDAOartist".into()),
            index: None,
            params: Some("wAEB8gECKAE%3D".into()),
            start_seconds: 0.0,
        })
        .await;
        let seen = r.until(PlayState::Playing).await;
        no_errors(&seen);
        assert_eq!(
            r.source.requests()[0],
            NextRequest {
                playlist_id: Some("RDAOartist".into()),
                params: Some("wAEB8gECKAE%3D".into()),
                ..NextRequest::default()
            }
        );
        // A lone song's radio and a radio by its seed carry them too.
        for (video, list) in [
            (Some(vid('A')), None),
            (Some(vid('A')), Some(format!("RDAMVM{}", vid('A')))),
        ] {
            r.send(EngineCmd::Play {
                video_id: video.clone(),
                playlist_id: list.clone(),
                index: None,
                params: Some("pp".into()),
                start_seconds: 0.0,
            })
            .await;
            r.until_song(&vid('A'), PlayState::Playing).await;
            let last = r.source.requests().last().cloned().unwrap();
            assert_eq!(last.params.as_deref(), Some("pp"));
            assert_eq!(last.video_id, video);
        }
    }

    #[tokio::test]
    async fn ended_plays_next() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "AB", None)],
            fast: true,
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        r.until_song(&vid('B'), PlayState::Playing).await;
        // B is the last song and the radio has nothing more: the end stops, keeping B.
        let seen = r.until(PlayState::Stopped).await;
        no_errors(&seen);
        assert_eq!(r.status().await.video_id, Some(vid('B')));
        assert_eq!(r.started(), [vid('A'), vid('B')]);
    }

    #[tokio::test]
    async fn end_of_queue_waits_for_radio() {
        // Review Focus 2: the last song ends while the radio request is still out.
        let mut r = rig(Setup {
            pages: vec![
                ok("PLone", 0, "A", None),
                // A radio starts with its seed song, already in the queue.
                ok(&radio_of('A'), 600, "ABC", None),
            ],
            fast: true,
            ..Setup::default()
        })
        .await;
        r.play_list("PLone", None).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        let seen = r.until_song(&vid('B'), PlayState::Playing).await;
        no_errors(&seen);
        // It waited (buffering) rather than stopping, and nothing played twice (C may be
        // preloaded behind B already).
        assert!(
            !states(&seen).iter().any(|s| s.state == PlayState::Stopped),
            "{seen:?}"
        );
        let started = r.started();
        assert_eq!(started[..2], [vid('A'), vid('B')]);
        assert!(started[2..].iter().all(|id| *id == vid('C')) && started.len() <= 3);
        let radio: Vec<_> = r
            .source
            .requests()
            .into_iter()
            .filter(|q| q.playlist_id.as_deref() == Some(radio_of('A').as_str()))
            .collect();
        assert_eq!(radio.len(), 1, "one radio request");
        let q = r.queue().await;
        assert_eq!(q.items.len(), 3, "the seed isn't queued twice");
    }

    #[tokio::test]
    async fn needs_more_fetches_radio_once() {
        let mut r = rig(Setup {
            pages: vec![
                ok("PLlist", 0, "ABC", None),
                ok(&radio_of('C'), 300, "CD", Some("CONT1")),
            ],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        // Changes while the radio request is out ask for nothing more.
        r.send(EngineCmd::Repeat(Repeat::Off)).await;
        r.send(EngineCmd::Shuffle(false)).await;
        r.send(EngineCmd::QueueAdd {
            added: oneshot::channel().0,
            songs: vec![],
            at: AddAt::End,
        })
        .await;
        let q = loop {
            let q = r.until_queue().await;
            if q.items.len() == 4 {
                break q;
            }
        };
        assert_eq!(q.items[3].song.video_id, vid('D'));
        // Two after B: the queue needs more, and continues the radio it now plays from.
        r.send(EngineCmd::Next).await;
        r.until_song(&vid('B'), PlayState::Playing).await;
        // That continuation has no queue: no more songs. A, B, C, D: nothing asked at C.
        r.send(EngineCmd::Next).await;
        r.until_song(&vid('C'), PlayState::Playing).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let asked = r.source.requests();
        assert_eq!(
            asked,
            [
                NextRequest {
                    playlist_id: Some("PLlist".into()),
                    ..NextRequest::default()
                },
                // The radio of the queue's last song.
                NextRequest {
                    video_id: Some(vid('C')),
                    playlist_id: Some(radio_of('C')),
                    ..NextRequest::default()
                },
                NextRequest {
                    continuation: Some("CONT1".into()),
                    ..NextRequest::default()
                },
            ]
        );
    }

    /// The songs of the radio the engine starts once a list runs out are marked `radio`, and
    /// so are that radio's next pages; the list's own songs (its next pages too) are not. The
    /// widget's "Autoplay" divider goes before the first marked one.
    #[tokio::test]
    async fn songs_from_the_engines_own_radio_are_marked() {
        let mut r = rig(Setup {
            pages: vec![
                ok("PLlist", 0, "AB", Some("LIST2")),
                // The list's own second page.
                ok("LIST2", 0, "C", None),
                // Then the radio of its last song, and that radio's next page.
                ok(&radio_of('C'), 0, "CD", Some("RAD2")),
                ok("RAD2", 0, "E", None),
            ],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        let radio = |q: &QueueView| -> Vec<(String, bool)> {
            q.items
                .iter()
                .map(|i| (i.song.video_id[..1].to_string(), i.song.radio))
                .collect()
        };
        let want = |s: &[(&str, bool)]| -> Vec<(String, bool)> {
            s.iter().map(|(v, b)| ((*v).to_string(), *b)).collect()
        };
        let mut q = r.queue().await;
        for skip in 0..6 {
            if q.items.len() == 5 {
                break;
            }
            // Each step plays on, so the queue asks for its next page.
            if skip < 4 {
                r.send(EngineCmd::Next).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            q = r.queue().await;
        }
        assert_eq!(
            radio(&q),
            want(&[
                ("A", false),
                ("B", false),
                ("C", false),
                ("D", true),
                ("E", true)
            ])
        );
    }

    /// What lyrics learn of a song (`EngineCmd::LyricsSong`): the shown song's details as the
    /// state has them, any queued song's from its queue item, nothing for a song not here.
    #[tokio::test]
    async fn lyrics_learn_a_songs_details_from_the_state_and_the_queue() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "AB", None)],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        let ask = |id: String| {
            let cmds = r.cmds.clone();
            async move {
                let (reply, rx) = oneshot::channel();
                cmds.send(EngineCmd::LyricsSong {
                    video_id: id,
                    wait: false,
                    reply,
                })
                .await
                .unwrap();
                rx.await.unwrap()
            }
        };
        let facts = |c: char| crate::lyrics::SongFacts {
            title: format!("Title {c}"),
            artist: "One, Two".into(),
            album: Some("Album".into()),
            length_seconds: 2,
        };
        assert_eq!(ask(vid('A')).await, Some(facts('A')));
        assert_eq!(ask(vid('B')).await, Some(facts('B')));
        assert_eq!(ask(vid('Z')).await, None);
    }

    /// Fix round 1: lyrics asked for the song just played by id, before its details land,
    /// wait for them (here: its link resolves 300 ms later) and then get them. A song that is
    /// not current is answered at once, and a wait ends when another song becomes current.
    #[tokio::test]
    async fn lyrics_wait_for_the_current_songs_details() {
        async fn ask(
            cmds: &mpsc::Sender<EngineCmd>,
            id: &str,
            wait: bool,
        ) -> oneshot::Receiver<Option<crate::lyrics::SongFacts>> {
            let (reply, rx) = oneshot::channel();
            cmds.send(EngineCmd::LyricsSong {
                video_id: id.into(),
                wait,
                reply,
            })
            .await
            .unwrap();
            rx
        }
        let mut r = rig(Setup {
            delays: vec![("AAAAAAAAAAA", 300)],
            ..Setup::default()
        })
        .await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Buffering).await;
        // Without waiting: nothing known yet.
        assert_eq!(
            ask(&r.cmds, "AAAAAAAAAAA", false).await.await.unwrap(),
            None
        );
        // A song that is not current: answered at once, even when asked to wait.
        assert_eq!(ask(&r.cmds, "BBBBBBBBBBB", true).await.await.unwrap(), None);
        let started = std::time::Instant::now();
        let facts = ask(&r.cmds, "AAAAAAAAAAA", true)
            .await
            .await
            .unwrap()
            .unwrap();
        assert_eq!(facts.title, "Song AAAAAAAAAAA");
        assert_eq!(facts.artist, "Artist");
        assert!(started.elapsed() >= Duration::from_millis(150), "it waited");

        // Another song becoming current ends a wait, with what is known of the asked one.
        let mut r = rig(Setup {
            delays: vec![("AAAAAAAAAAA", 5_000)],
            ..Setup::default()
        })
        .await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Buffering).await;
        let rx = ask(&r.cmds, "AAAAAAAAAAA", true).await;
        r.play("BBBBBBBBBBB").await;
        let got = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("answered when the song changed");
        assert_eq!(got.unwrap(), None);
    }

    /// A lone song's radio is the queue the user asked for (YouTube Music shows it as the
    /// queue, with no Autoplay divider): its songs are not marked.
    #[tokio::test]
    async fn a_lone_songs_radio_is_not_marked() {
        let mut r = rig(Setup {
            pages: vec![ok(&radio_of('A'), 0, "ABC", Some("RAD2"))],
            ..Setup::default()
        })
        .await;
        r.play(&vid('A')).await;
        let q = loop {
            let q = r.until_queue().await;
            if q.items.len() == 3 {
                break q;
            }
        };
        assert!(q.items.iter().all(|i| !i.song.radio), "{q:?}");
    }

    /// A radio the engine started keeps marking its songs after a restart: its next page is
    /// still that radio's.
    #[tokio::test]
    async fn a_resumed_engine_radio_keeps_marking() {
        let saved = Saved {
            queue: vec![
                song('A'),
                SongItem {
                    radio: true,
                    ..song('B')
                },
            ],
            source_playlist: Some("PLlist".into()),
            continuation: Some("RAD9".into()),
            continuation_radio: true,
            ..Saved::default()
        };
        let (writer, saves) = recorder();
        let mut r = rig(Setup {
            pages: vec![ok("RAD9", 0, "CD", Some("RAD10"))],
            saved: Some(saved),
            writer: Some(writer),
            ..Setup::default()
        })
        .await;
        let q = r.queue().await;
        assert!(q.items[1].song.radio, "kept from state.json");
        r.send(EngineCmd::Toggle).await;
        r.until(PlayState::Playing).await;
        let t = std::time::Instant::now();
        let q = loop {
            let q = r.queue().await;
            if q.items.len() == 4 || t.elapsed() > Duration::from_secs(3) {
                break q;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let marks: Vec<bool> = q.items.iter().map(|i| i.song.radio).collect();
        assert_eq!(marks, [false, true, true, true]);
        // And it is saved that way (the queue change was saved; the radio's page was its last).
        let n = saves_settle(&saves, 1);
        let last = saves.lock().unwrap()[n - 1].clone();
        assert!(last.continuation_radio);
        assert_eq!(
            last.queue.iter().map(|s| s.radio).collect::<Vec<_>>(),
            [false, true, true, true]
        );
    }

    #[tokio::test]
    async fn unavailable_song_is_skipped() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            failures: vec![("BBBBBBBBBBB", Error::Unavailable("not here".into()))],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", Some(1)).await;
        let seen = r.until_song(&vid('C'), PlayState::Playing).await;
        assert_eq!(errors(&seen), ["unavailable"]);
        assert_eq!(r.started(), [vid('C')]);
        assert_eq!(r.queue().await.current_id, Some(3));
    }

    #[tokio::test]
    async fn a_private_or_age_checked_song_is_skipped_not_signed_out() {
        // What the TV client's LOGIN_REQUIRED for a private video or an age check becomes
        // (`innertube::player`): that song's failure, so the queue goes on.
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            failures: vec![
                (
                    "AAAAAAAAAAA",
                    Error::StreamFailed("This is a private video.".into()),
                ),
                (
                    "BBBBBBBBBBB",
                    Error::StreamFailed("Sign in to confirm your age".into()),
                ),
            ],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        let seen = r.until_song(&vid('C'), PlayState::Playing).await;
        assert_eq!(errors(&seen), ["stream_failed", "stream_failed"]);
        assert_eq!(r.started(), [vid('C')]);
    }

    #[tokio::test]
    async fn all_unplayable_stops_after_one_pass() {
        // Review Focus 3: with repeat on, a queue of nothing but unplayable songs must not
        // skip round for ever.
        let gone = || Error::Unavailable("not here".into());
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            failures: vec![
                ("AAAAAAAAAAA", gone()),
                ("BBBBBBBBBBB", gone()),
                ("CCCCCCCCCCC", gone()),
            ],
            ..Setup::default()
        })
        .await;
        r.send(EngineCmd::Repeat(Repeat::All)).await;
        r.play_list("PLlist", Some(1)).await;
        // B, C, then A (repeat all wraps), the last one tried.
        let seen = r.until_song(&vid('A'), PlayState::Stopped).await;
        assert_eq!(errors(&seen), ["unavailable"; 3]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(r.calls(), [vid('B'), vid('C'), vid('A')], "each tried once");
        assert_eq!(r.status().await.state, PlayState::Stopped);
        assert!(r.started().is_empty());
    }

    #[tokio::test]
    async fn a_failure_while_paused_holds_the_next_song() {
        // Paused while A loads, and A fails: B becomes current, paused and not fetched (a
        // pause must stop the skipping, 2026-11-27), and a play fetches and plays it.
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            failures: vec![("AAAAAAAAAAA", Error::Unavailable("not here".into()))],
            delays: vec![("AAAAAAAAAAA", 200)],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        r.send(EngineCmd::Pause).await;
        r.until(PlayState::Paused).await;
        let seen = r.until_song(&vid('B'), PlayState::Paused).await;
        assert_eq!(errors(&seen), ["unavailable"]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(r.calls(), [vid('A')], "B is not fetched while paused");
        assert_eq!(r.queue().await.current_id, Some(2));
        let status = r.status().await;
        assert_eq!(status.state, PlayState::Paused);
        assert_eq!(status.meta.unwrap().title, "Title B");
        r.send(EngineCmd::Toggle).await;
        r.until_song(&vid('B'), PlayState::Playing).await;
        // Calls after these are C's prefetch and preload while B plays.
        assert_eq!(r.calls()[..2], [vid('A'), vid('B')]);
        assert_eq!(r.started()[0], vid('B'));
    }

    #[tokio::test]
    async fn five_failures_in_a_row_stop_a_long_queue() {
        // Eight songs, none playable: it stops after five, not after a whole pass.
        let gone = || Error::Unavailable("not here".into());
        let letters = "ABCDEFGH";
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, letters, None)],
            failures: letters
                .chars()
                .map(|c| (&*Box::leak(vid(c).into_boxed_str()), gone()))
                .collect(),
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        let seen = r.until_song(&vid('E'), PlayState::Stopped).await;
        assert_eq!(errors(&seen), ["unavailable"; 5]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(r.calls(), "ABCDE".chars().map(vid).collect::<Vec<_>>());
        assert_eq!(r.status().await.state, PlayState::Stopped);
    }

    #[tokio::test]
    async fn the_one_pass_stop_still_counts_across_a_hold() {
        // Repeat all, every song unplayable, paused during A: B is held; a play goes on, and
        // the run still stops after one pass, each song tried once.
        let gone = || Error::Unavailable("not here".into());
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            failures: vec![
                ("AAAAAAAAAAA", gone()),
                ("BBBBBBBBBBB", gone()),
                ("CCCCCCCCCCC", gone()),
            ],
            delays: vec![("AAAAAAAAAAA", 200)],
            ..Setup::default()
        })
        .await;
        r.send(EngineCmd::Repeat(Repeat::All)).await;
        r.play_list("PLlist", None).await;
        r.send(EngineCmd::Pause).await;
        r.until_song(&vid('B'), PlayState::Paused).await;
        r.send(EngineCmd::Toggle).await;
        r.until_song(&vid('C'), PlayState::Stopped).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(r.calls(), [vid('A'), vid('B'), vid('C')], "each tried once");
        assert_eq!(r.status().await.state, PlayState::Stopped);
    }

    #[tokio::test]
    async fn a_held_song_is_not_saved_at_the_last_songs_seek() {
        let server = server().await;
        let fake = Arc::new(Fake {
            base: server.base.clone(),
            delays: HashMap::new(),
            failures: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        let Built { mut engine, .. } =
            engine_for(&server, fake.clone(), Arc::default(), true, false);
        engine.queue = Queue::restore(vec![song('A'), song('B')], Some(0), None, Repeat::Off);
        engine.status.state = PlayState::Paused;
        // A seek in A that no tick or save has cleared yet.
        engine.seeked_to = Some(30.0);
        let b = engine.queue.next(false).cloned().unwrap();
        engine.hold(&b, 0.0);
        let saved = engine.saved();
        assert_eq!((saved.current_index, saved.position), (1, 0.0));
    }

    #[tokio::test]
    async fn an_endless_radio_of_unplayable_songs_stops_after_one_pass() {
        // A radio that keeps sending new songs, none of them playable: the queue grows with
        // every refill, so "a pass" is the queue's length when the skipping began (4: A and
        // its radio's first page), not its length now.
        let gone = || Error::Unavailable("not here".into());
        let letters = "ABCDEFGHIJKLMNOPQRS";
        let mut r = rig(Setup {
            pages: vec![
                (radio_of('A'), 0, Ok(page("BCD", Some("CONT1")))),
                ok("CONT1", 0, "EFG", Some("CONT2")),
                ok("CONT2", 0, "HIJ", Some("CONT3")),
                ok("CONT3", 0, "KLM", Some("CONT4")),
                ok("CONT4", 0, "NOP", Some("CONT5")),
                ok("CONT5", 0, "QRS", None),
            ],
            failures: letters
                .chars()
                .map(|c| (&*Box::leak(vid(c).into_boxed_str()), gone()))
                .collect(),
            // Each failure takes a moment, so every refill lands before the next skip: the
            // queue grows the way a real radio's would.
            delays: letters
                .chars()
                .map(|c| (&*Box::leak(vid(c).into_boxed_str()), 30))
                .collect(),
            ..Setup::default()
        })
        .await;
        r.play(&vid('A')).await;
        r.until_song(&vid('D'), PlayState::Stopped).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(r.calls(), [vid('A'), vid('B'), vid('C'), vid('D')]);
        assert_eq!(r.status().await.state, PlayState::Stopped);
    }

    /// An engine (not run) playing A, from a queue of `songs`, with A loaded and started.
    async fn playing(songs: Vec<SongItem>) -> (Built, Arc<Fake>, Server) {
        let server = server().await;
        let fake = Arc::new(Fake {
            base: server.base.clone(),
            delays: HashMap::new(),
            failures: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        let mut built = engine_for(&server, fake.clone(), Arc::default(), true, false);
        let engine = &mut built.engine;
        engine.queue.replace(songs, 0);
        engine.start_current(0.0);
        engine.on_resolved(Resolved {
            generation: engine.generation,
            result: Ok(fake.stream(&vid('A'))),
        });
        engine.on_audio(AudioEvent::Loading);
        engine.on_audio(AudioEvent::Started);
        (built, fake, server)
    }

    /// Hands the engine its preload resolves as they finish (its `run` loop would).
    async fn take_preloads(engine: &mut Engine) {
        let t = std::time::Instant::now();
        while engine.preload.as_ref().is_some_and(Preload::resolving) {
            assert!(
                t.elapsed() < Duration::from_secs(3),
                "the preload resolve hung"
            );
            match tokio::time::timeout(Duration::from_millis(50), engine.preloads_rx.recv()).await {
                Ok(Some(p)) => engine.on_preloaded(p),
                _ => continue,
            }
        }
    }

    fn long(c: char) -> SongItem {
        SongItem {
            length_seconds: 100,
            ..song(c)
        }
    }

    #[tokio::test]
    async fn next_link_prefetched_at_half() {
        let (built, fake, _server) = playing(vec![long('A'), long('B')]).await;
        let mut engine = built.engine;
        let has_b = |fake: &Fake| fake.calls.lock().unwrap().contains(&vid('B'));
        engine.maybe_prefetch(49.0);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!has_b(&fake), "nothing before half");
        engine.maybe_prefetch(50.0);
        let calls = fake.clone();
        eventually("B's link is fetched", || has_b(&calls)).await;
        // Only its link: B isn't downloaded at half.
        assert_eq!(*built.started.lock().unwrap(), [vid('A')]);
        assert_eq!(engine.status.video_id, Some(vid('A')));
    }

    #[tokio::test]
    async fn preload_starts_10_s_before_the_end() {
        let (built, _fake, _server) = playing(vec![long('A'), long('B')]).await;
        let mut engine = built.engine;
        engine.maybe_preload(89.0);
        assert!(engine.preload.is_none(), "nothing 11 s before the end");
        engine.maybe_preload(90.0);
        take_preloads(&mut engine).await;
        // B's download started and was handed to the audio thread; A is still current.
        assert_eq!(*built.started.lock().unwrap(), [vid('A'), vid('B')]);
        assert!(
            engine
                .preload
                .as_ref()
                .is_some_and(|p| p.ticket().is_some())
        );
        assert_eq!(engine.status.video_id, Some(vid('A')));
        // Once per next item.
        engine.maybe_preload(95.0);
        take_preloads(&mut engine).await;
        assert_eq!(*built.started.lock().unwrap(), [vid('A'), vid('B')]);
    }

    #[tokio::test]
    async fn advanced_makes_the_next_current() {
        let (built, _fake, _server) = playing(vec![long('A'), long('B')]).await;
        let mut engine = built.engine;
        let mut rx = built.events.subscribe();
        engine.maybe_preload(95.0);
        take_preloads(&mut engine).await;
        let ticket = engine.preload.as_ref().and_then(Preload::ticket).unwrap();
        let b = engine.queue.items()[1].id;
        // A seek near A's end that no tick or save has cleared yet.
        engine.seeked_to = Some(99.0);
        engine.on_audio(AudioEvent::Advanced(ticket));
        // B is current and playing, with no load (and no Buffering) of its own.
        assert_eq!(engine.status.video_id, Some(vid('B')));
        assert_eq!(engine.status.queue_id, Some(b));
        assert_eq!(engine.status.state, PlayState::Playing);
        assert_eq!(engine.queue.current().map(|i| i.id), Some(b));
        assert!(engine.loaded && engine.started);
        assert!(engine.preload.is_none());
        assert_eq!(*built.started.lock().unwrap(), [vid('A'), vid('B')]);
        let mut saw_queue = false;
        while let Ok(e) = rx.try_recv() {
            match e {
                EngineEvent::State(s) => {
                    assert_ne!(s.state, PlayState::Buffering, "{s:?}");
                    assert!(s.position < 99.0, "B is not at A's seek: {s:?}");
                }
                EngineEvent::Queue { current_id, .. } => saw_queue = current_id == Some(b),
                _ => {}
            }
        }
        assert!(saw_queue, "a queue event with B current");
        assert_eq!(engine.status.meta.as_ref().unwrap().title, "Title B");
    }

    #[tokio::test]
    async fn a_stale_advance_plays_the_real_next() {
        // The preload was replaced (the queue changed) just as the audio thread moved on to
        // it: the engine plays the queue's real next item instead.
        let (built, _fake, _server) = playing(vec![long('A'), long('B'), long('C')]).await;
        let mut engine = built.engine;
        engine.maybe_preload(95.0);
        take_preloads(&mut engine).await;
        let stale = engine.preload.as_ref().and_then(Preload::ticket).unwrap();
        let c = engine.queue.items()[2].id;
        engine.handle(EngineCmd::QueueMove { id: c, index: 1 });
        assert!(
            engine
                .preload
                .as_ref()
                .is_none_or(|p| p.queue_id != engine.queue.items()[2].id),
            "B's preload is gone"
        );
        engine.on_audio(AudioEvent::Advanced(stale));
        assert_eq!(engine.status.video_id, Some(vid('C')));
        assert_eq!(engine.queue.current().map(|i| i.id), Some(c));
    }

    #[tokio::test]
    async fn queue_changes_replace_the_preload() {
        let (built, _fake, _server) = playing(vec![long('A'), long('B'), long('C')]).await;
        let mut engine = built.engine;
        engine.maybe_preload(95.0);
        take_preloads(&mut engine).await;
        let [_, b, c] = [0, 1, 2].map(|i| engine.queue.items()[i].id);
        assert_eq!(engine.preload.as_ref().map(|p| p.queue_id), Some(b));
        // Seek and pause keep it.
        engine.handle(EngineCmd::Pause);
        engine.handle(EngineCmd::Seek(50.0));
        assert_eq!(engine.preload.as_ref().map(|p| p.queue_id), Some(b));
        engine.handle(EngineCmd::Toggle);
        // Repeat one: the next is A itself.
        engine.handle(EngineCmd::Repeat(Repeat::One));
        assert!(engine.preload.is_none(), "dropped when the next changed");
        engine.handle(EngineCmd::Repeat(Repeat::Off));
        // Removing the next item.
        engine.maybe_preload(95.0);
        take_preloads(&mut engine).await;
        assert_eq!(engine.preload.as_ref().map(|p| p.queue_id), Some(b));
        engine.handle(EngineCmd::QueueRemove(b));
        assert!(engine.preload.as_ref().is_none_or(|p| p.queue_id == c));
        // A new play drops it too.
        engine.maybe_preload(95.0);
        take_preloads(&mut engine).await;
        assert_eq!(engine.preload.as_ref().map(|p| p.queue_id), Some(c));
        engine.handle(EngineCmd::Play {
            video_id: Some(vid('D')),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        assert!(engine.preload.is_none());
    }

    #[tokio::test]
    async fn a_next_in_the_handover_window_ends_the_old_report_at_its_end() {
        // The audio thread has moved on to the preload (B), but the engine hasn't taken the
        // `Advanced` yet when a Next comes: the player's position is already B's. A's report
        // must end where A really stopped (its end), not at B's few tenths of a second.
        let server = server().await;
        let fake = Arc::new(Fake {
            base: server.base.clone(),
            delays: HashMap::new(),
            failures: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        // In real time, so B's position grows at a known pace.
        let built = engine_for(&server, fake.clone(), Arc::default(), false, false);
        let mut engine = built.engine;
        let reports = Arc::new(FakeReports::default());
        engine.report_with(Reporter::new(reports.clone()));
        let audio = engine.player.events();
        engine
            .queue
            .replace(vec![song('A'), song('B'), song('C')], 0);
        engine.start_current(0.0);
        engine.on_resolved(Resolved {
            generation: engine.generation,
            result: Ok(fake.stream(&vid('A'))),
        });
        engine.on_audio(AudioEvent::Loading);
        engine.on_audio(AudioEvent::Started);
        // A 2 s song: under 10 s left, so B is preloaded at once.
        engine.maybe_preload(0.0);
        take_preloads(&mut engine).await;
        let ticket = engine.preload.as_ref().and_then(Preload::ticket).unwrap();
        // Wait (off the engine) for the audio thread's handover to B.
        let waited = tokio::task::spawn_blocking(move || {
            loop {
                match audio.recv_timeout(Duration::from_secs(5)) {
                    Ok(AudioEvent::Advanced(t)) if t == ticket => return true,
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .unwrap();
        assert!(waited, "the audio thread moved on to B");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(engine.player.position() < 1.5, "the position is B's now");
        engine.handle(EngineCmd::Next);
        eventually("A's last ping", || reports.finals() == 1).await;
        let ranges = reports.watch_ranges();
        let end = ranges.iter().map(|r| r.1).fold(0.0, f64::max);
        assert!(end > 1.9, "A's report ended at {end}: {ranges:?}");
    }

    #[tokio::test]
    async fn skip_uses_the_preloaded_track() {
        let (built, fake, _server) = playing(vec![long('A'), long('B')]).await;
        let mut engine = built.engine;
        engine.maybe_preload(95.0);
        take_preloads(&mut engine).await;
        let calls = fake.calls.lock().unwrap().len();
        engine.handle(EngineCmd::Next);
        // B loads at once from its preloaded download: no new resolve, no second download.
        assert_eq!(engine.status.video_id, Some(vid('B')));
        assert!(engine.loaded);
        assert_eq!(fake.calls.lock().unwrap().len(), calls);
        assert_eq!(*built.started.lock().unwrap(), [vid('A'), vid('B')]);
    }

    #[tokio::test]
    async fn ended_hands_over_to_the_preloaded_next() {
        // The whole path, in real time: B follows A with no load of its own.
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "AB", None)],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        let seen = r.until_song(&vid('B'), PlayState::Playing).await;
        no_errors(&seen);
        assert!(
            !states(&seen)
                .iter()
                .any(|s| s.video_id == Some(vid('B')) && s.state != PlayState::Playing),
            "B went straight to playing: {seen:?}"
        );
        assert_eq!(r.started(), [vid('A'), vid('B')]);
        let seen = r.until(PlayState::Stopped).await;
        no_errors(&seen);
    }

    #[tokio::test]
    async fn seek_past_end_acts_like_next() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "AB", None)],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        r.send(EngineCmd::Seek(5.0)).await;
        let seen = r.until_song(&vid('B'), PlayState::Playing).await;
        assert!(
            !seen
                .iter()
                .any(|e| matches!(e, EngineEvent::Position { seeked: true, .. })),
            "no seek is reported: {seen:?}"
        );
        assert_eq!(r.started(), [vid('A'), vid('B')]);
        // The next song shows its own album link.
        assert_eq!(r.status().await.album_id, "MPREb_B");
    }

    #[tokio::test]
    async fn meta_comes_from_queue_item_not_oembed() {
        // The queue item has no length: that one gap is filled from the resolver.
        let mut r = rig(Setup {
            pages: vec![(
                "PLlist".into(),
                0,
                Ok(NextPage {
                    items: vec![SongItem {
                        length_seconds: 0,
                        ..song('A')
                    }],
                    ..NextPage::default()
                }),
            )],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        let seen = r.until_song(&vid('A'), PlayState::Playing).await;
        let from_queue = TrackMeta {
            title: "Title A".into(),
            artist: "One, Two".into(),
            length_seconds: 0,
            thumbnail: Some("https://i.ytimg.com/A.jpg".into()),
        };
        // Known at once, before the link is resolved.
        let first = states(&seen)
            .into_iter()
            .find(|s| s.video_id == Some(vid('A')))
            .unwrap();
        assert_eq!(first.meta, Some(from_queue.clone()));
        let status = r.status().await;
        assert_eq!(
            status.meta,
            Some(TrackMeta {
                length_seconds: 2,
                ..from_queue
            })
        );
        assert_eq!(status.album.as_deref(), Some("Album"));
        assert_eq!(first.album_id, "MPREb_A", "known at once, as the album is");
        assert_eq!(status.album_id, "MPREb_A");

        // A raw song id with no queue details: the resolver's details, and no album link.
        r.play("XXXXXXXXXXX").await;
        r.until_song("XXXXXXXXXXX", PlayState::Playing).await;
        let status = r.status().await;
        assert_eq!(status.meta, Some(meta("XXXXXXXXXXX")));
        assert_eq!(status.album_id, "");
    }

    #[tokio::test]
    async fn play_without_anything_starts_liked_songs() {
        let mut r = rig(Setup {
            pages: vec![ok("LM", 0, "AB", None)],
            ..Setup::default()
        })
        .await;
        r.send(EngineCmd::Play {
            video_id: None,
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        })
        .await;
        let seen = r.until_song(&vid('A'), PlayState::Playing).await;
        no_errors(&seen);
        assert_eq!(
            r.source.requests()[0],
            NextRequest {
                playlist_id: Some("LM".into()),
                ..NextRequest::default()
            }
        );
    }

    #[tokio::test]
    async fn play_with_songs_queued_but_none_current_plays_them_not_liked_songs() {
        let mut r = rig(Setup {
            pages: vec![ok("LM", 0, "XY", None)],
            ..Setup::default()
        })
        .await;
        // Songs added to an empty queue: none is current yet (ruling S8).
        let (added, ok_rx) = oneshot::channel();
        r.send(EngineCmd::QueueAdd {
            songs: vec![song('B'), song('C')],
            at: AddAt::End,
            added,
        })
        .await;
        assert!(ok_rx.await.unwrap());
        let before = r.queue().await;
        assert_eq!(before.current_id, None);
        r.send(EngineCmd::Play {
            video_id: None,
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        })
        .await;
        let seen = r.until_song(&vid('B'), PlayState::Playing).await;
        no_errors(&seen);
        let q = r.queue().await;
        let ids: Vec<_> = q.items.iter().map(|i| i.song.video_id.clone()).collect();
        assert_eq!(ids, [vid('B'), vid('C')], "the queue is kept");
        assert_eq!(q.current_id, Some(id_of(&before, 'B')));
        assert!(
            !r.source
                .requests()
                .iter()
                .any(|q| q.playlist_id.as_deref() == Some(LIKED_SONGS)),
            "Liked songs are not asked for"
        );
    }

    #[tokio::test]
    async fn toggle_with_songs_queued_but_none_current_plays_them() {
        let mut r = rig(Setup {
            pages: vec![ok("LM", 0, "XY", None)],
            ..Setup::default()
        })
        .await;
        r.send(EngineCmd::QueueAdd {
            songs: vec![song('B'), song('C')],
            at: AddAt::End,
            added: oneshot::channel().0,
        })
        .await;
        // MPRIS Play and PlayPause from Stopped come here too.
        r.send(EngineCmd::Toggle).await;
        r.until_song(&vid('B'), PlayState::Playing).await;
        // (The radio of the queue's last song may be asked for now that B plays.)
        assert!(
            !r.source
                .requests()
                .iter()
                .any(|q| q.playlist_id.as_deref() == Some(LIKED_SONGS)),
            "{:?}",
            r.source.requests()
        );
    }

    #[tokio::test]
    async fn adding_to_a_queue_with_nothing_current_fetches_no_radio() {
        let r = rig(Setup {
            pages: vec![ok(&radio_of('B'), 0, "BXY", None)],
            ..Setup::default()
        })
        .await;
        let (added, ok_rx) = oneshot::channel();
        r.send(EngineCmd::QueueAdd {
            songs: vec![song('B')],
            at: AddAt::End,
            added,
        })
        .await;
        assert!(ok_rx.await.unwrap());
        // Let a request (if one went out) land.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            r.source.requests().is_empty(),
            "nothing plays yet, so no radio: {:?}",
            r.source.requests()
        );
        assert_eq!(r.queue().await.items.len(), 1);
    }

    /// An engine (not run) whose queue requests never answer by themselves: the tests hand it
    /// the list with `on_load`, when they choose.
    async fn idle_engine() -> (Built, Server) {
        let server = server().await;
        let fake = Arc::new(Fake {
            base: server.base.clone(),
            delays: HashMap::new(),
            failures: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        let built = engine_for(&server, fake, Arc::default(), true, false);
        (built, server)
    }

    fn add(engine: &mut Engine, songs: &str, at: AddAt) {
        engine.handle(EngineCmd::QueueAdd {
            songs: songs.chars().map(song).collect(),
            at,
            added: oneshot::channel().0,
        });
    }

    fn queue_ids(engine: &Engine) -> Vec<(String, u64)> {
        engine
            .queue
            .items()
            .iter()
            .map(|i| (i.song.video_id.clone(), i.id))
            .collect()
    }

    fn order(engine: &Engine) -> Vec<String> {
        engine
            .queue
            .items()
            .iter()
            .map(|i| i.song.video_id.clone())
            .collect()
    }

    #[tokio::test]
    async fn a_song_added_and_playing_before_the_radio_lands_stays_current() {
        // The review's repro: A alone, its radio slow; A ends; the user adds B, which plays;
        // then the radio lands. B must stay current under the same queue id, and no song is
        // lost.
        let (mut built, _server) = idle_engine().await;
        let engine = &mut built.engine;
        engine.handle(EngineCmd::Play {
            video_id: Some(vid('A')),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        // A ends while its radio is still on the way: the engine waits.
        engine.advance(true, true);
        assert!(engine.waiting);
        add(engine, "B", AddAt::End);
        assert_eq!(engine.status.video_id, Some(vid('B')));
        let b = engine.queue.current().unwrap().id;
        assert_eq!(engine.status.queue_id, Some(b));

        engine.on_load(Ok(page("ACD", None)));
        // A (heard), B (playing), then the radio's songs to come.
        assert_eq!(order(engine), [vid('A'), vid('B'), vid('C'), vid('D')]);
        assert_eq!(engine.queue.current().map(|i| i.id), Some(b));
        assert_eq!(engine.status.queue_id, Some(b));
        assert_eq!(engine.status.video_id, Some(vid('B')));
        assert_eq!(
            engine
                .queue
                .peek_next(false)
                .map(|i| i.song.video_id.clone()),
            Some(vid('C'))
        );
    }

    #[tokio::test]
    async fn songs_added_while_the_list_loads_are_added_again_after_it() {
        let (mut built, _server) = idle_engine().await;
        let engine = &mut built.engine;
        engine.handle(EngineCmd::Play {
            video_id: Some(vid('A')),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        add(engine, "B", AddAt::End);
        add(engine, "X", AddAt::Next);
        add(engine, "Y", AddAt::Next);
        let before: HashMap<String, u64> = queue_ids(engine).into_iter().collect();
        let a_before = before[&vid('A')];
        engine.on_load(Ok(page("ACD", None)));
        // As if added after it landed: next ones right after A, the end one at the end, each
        // with the queue id it already had.
        assert_eq!(
            order(engine),
            [vid('A'), vid('Y'), vid('X'), vid('C'), vid('D'), vid('B')]
        );
        for c in ['B', 'X', 'Y'] {
            let id = queue_ids(engine)
                .into_iter()
                .find(|(v, _)| *v == vid(c))
                .unwrap()
                .1;
            assert_eq!(id, before[&vid(c)], "{c} keeps its id");
        }
        // A (the seed) is current, as the list's own item.
        let a = engine.queue.current().unwrap();
        assert_eq!(a.song.video_id, vid('A'));
        assert_ne!(a.id, a_before);
        assert_eq!(engine.status.queue_id, Some(a.id));
    }

    fn named_songs(prefix: &str, n: usize) -> Vec<SongItem> {
        (0..n)
            .map(|i| SongItem {
                video_id: format!("{prefix}{i}"),
                ..song('N')
            })
            .collect()
    }

    fn named_page(prefix: &str, n: usize) -> NextPage {
        NextPage {
            items: named_songs(prefix, n),
            ..page("", None)
        }
    }

    fn add_songs(engine: &mut Engine, songs: Vec<SongItem>, at: AddAt) {
        engine.handle(EngineCmd::QueueAdd {
            songs,
            at,
            added: oneshot::channel().0,
        });
    }

    #[tokio::test]
    async fn adds_during_load_respect_the_cap() {
        // Step 2 parked item: songs added while a list loads were put back on top of a full
        // list, so the queue went past MAX_ITEMS until the next refill trimmed it.
        let (mut built, _server) = idle_engine().await;
        let engine = &mut built.engine;
        engine.handle(EngineCmd::Play {
            video_id: Some("l0".into()),
            playlist_id: Some("PLlist".into()),
            index: Some(0),
            params: None,
            start_seconds: 0.0,
        });
        add_songs(engine, named_songs("e", 600), AddAt::End);
        add_songs(engine, named_songs("n", 10), AddAt::Next);
        let added: HashMap<String, u64> = queue_ids(engine)
            .into_iter()
            .filter(|(v, _)| !v.starts_with('l'))
            .collect();
        assert_eq!(added.len(), 610);
        engine.on_load(Ok(named_page("l", MAX_ITEMS)));
        // The list gives way: every song the user added stays, with its id, and the queue
        // holds exactly the cap, the seed current.
        assert_eq!(engine.queue.len(), MAX_ITEMS);
        let after: HashMap<String, u64> = queue_ids(engine).into_iter().collect();
        for (v, id) in &added {
            assert_eq!(after.get(v), Some(id), "{v} keeps its place in the queue");
        }
        assert_eq!(engine.queue.current().unwrap().song.video_id, "l0");

        // No seed: the list's start song still makes it, with room for one.
        engine.handle(EngineCmd::Play {
            video_id: None,
            playlist_id: Some("PLother".into()),
            index: Some(3),
            params: None,
            start_seconds: 0.0,
        });
        add_songs(engine, named_songs("u", MAX_ITEMS - 1), AddAt::End);
        engine.on_load(Ok(named_page("p", 500)));
        assert_eq!(engine.queue.len(), MAX_ITEMS);
        assert_eq!(engine.queue.current().unwrap().song.video_id, "p3");
        assert_eq!(engine.status.video_id.as_deref(), Some("p3"));
    }

    #[tokio::test]
    async fn a_list_with_no_room_left_plays_the_songs_added() {
        // The user filled the queue while a list with no song picked loaded: the list has no
        // room, so the first song added plays instead of the engine hanging on Buffering.
        let (mut built, _server) = idle_engine().await;
        let engine = &mut built.engine;
        engine.handle(EngineCmd::Play {
            video_id: None,
            playlist_id: Some("PLlist".into()),
            index: None,
            params: None,
            start_seconds: 30.0,
        });
        add_songs(engine, named_songs("u", MAX_ITEMS), AddAt::End);
        engine.on_load(Ok(named_page("p", 50)));
        assert_eq!(engine.queue.len(), MAX_ITEMS);
        assert!(order(engine).iter().all(|v| v.starts_with('u')));
        assert_eq!(engine.queue.current().unwrap().song.video_id, "u0");
        assert_eq!(engine.status.video_id.as_deref(), Some("u0"));
        assert_ne!(engine.status.state, PlayState::Stopped);
        // From its start: the second the play named was the list's start song's.
        assert_eq!(engine.status.position, 0.0);
    }

    #[tokio::test]
    async fn a_list_with_no_room_left_keeps_the_added_song_playing() {
        // As above, but the user skipped to the first song added, which plays: it stays
        // current with its queue id, and nothing added is lost.
        let (mut built, _server) = idle_engine().await;
        let engine = &mut built.engine;
        engine.handle(EngineCmd::Play {
            video_id: None,
            playlist_id: Some("PLlist".into()),
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        add_songs(engine, named_songs("u", MAX_ITEMS), AddAt::End);
        engine.handle(EngineCmd::Next);
        assert_eq!(engine.status.video_id.as_deref(), Some("u0"));
        let u0 = engine.queue.current().unwrap().id;
        engine.on_load(Ok(named_page("p", 50)));
        assert_eq!(engine.queue.len(), MAX_ITEMS);
        assert_eq!(
            order(engine),
            named_songs("u", MAX_ITEMS)
                .into_iter()
                .map(|s| s.video_id)
                .collect::<Vec<_>>()
        );
        assert_eq!(engine.queue.current().map(|i| i.id), Some(u0));
        assert_eq!(engine.status.queue_id, Some(u0));
        assert_eq!(engine.status.video_id.as_deref(), Some("u0"));
        assert_eq!(
            engine
                .queue
                .peek_next(false)
                .map(|i| i.song.video_id.clone()),
            Some("u1".into())
        );
    }

    #[tokio::test]
    async fn failed_unpicked_list_keeps_a_playing_song() {
        // Step 2 parked item: a playlist with no song picked fails to load while a song the
        // user added and skipped to plays; the engine said Stopped over it.
        let (mut built, _server) = idle_engine().await;
        let engine = &mut built.engine;
        engine.handle(EngineCmd::Play {
            video_id: None,
            playlist_id: Some("PLlist".into()),
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        add(engine, "X", AddAt::End);
        engine.handle(EngineCmd::Next);
        assert_eq!(engine.status.video_id, Some(vid('X')));
        let state = engine.status.state;
        assert_ne!(state, PlayState::Stopped);
        engine.on_load(Err(Error::Network("down".into())));
        assert_eq!(engine.status.state, state);
        assert_eq!(engine.status.video_id, Some(vid('X')));
        assert_eq!(
            engine.queue.current().map(|i| i.song.video_id.clone()),
            Some(vid('X'))
        );

        // With nothing playing, the failure still stops.
        engine.handle(EngineCmd::Play {
            video_id: None,
            playlist_id: Some("PLlist".into()),
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        add(engine, "Y", AddAt::End);
        engine.on_load(Err(Error::Network("down".into())));
        assert_eq!(engine.status.state, PlayState::Stopped);
    }

    #[tokio::test]
    async fn a_song_played_before_a_list_with_no_seed_lands_stays_current() {
        // A playlist without a song: while it loads, the user adds X and skips to it.
        let (mut built, _server) = idle_engine().await;
        let engine = &mut built.engine;
        engine.handle(EngineCmd::Play {
            video_id: None,
            playlist_id: Some("PLlist".into()),
            index: Some(1),
            params: None,
            start_seconds: 0.0,
        });
        add(engine, "X", AddAt::End);
        add(engine, "Z", AddAt::End);
        engine.handle(EngineCmd::Next);
        assert_eq!(engine.status.video_id, Some(vid('X')));
        let x = engine.queue.current().unwrap().id;
        engine.on_load(Ok(page("ABC", None)));
        // X stays current; the list's start song (B) comes next; Z, added to the end, last.
        assert_eq!(engine.queue.current().map(|i| i.id), Some(x));
        assert_eq!(engine.status.queue_id, Some(x));
        assert_eq!(engine.status.video_id, Some(vid('X')));
        assert_eq!(
            order(engine),
            [vid('A'), vid('X'), vid('B'), vid('C'), vid('Z')]
        );
    }

    #[tokio::test]
    async fn a_seed_missing_from_its_list_gets_its_links_details_in_the_queue() {
        // Both orders: the link before the list lands, and after.
        for link_first in [true, false] {
            let server = server().await;
            let fake = Arc::new(Fake {
                base: server.base.clone(),
                delays: HashMap::new(),
                failures: HashMap::new(),
                calls: Mutex::new(Vec::new()),
                known: Mutex::new(Vec::new()),
            });
            let mut built = engine_for(&server, fake.clone(), Arc::default(), true, false);
            let engine = &mut built.engine;
            engine.handle(EngineCmd::Play {
                video_id: Some(vid('A')),
                playlist_id: Some("PLlist".into()),
                index: None,
                params: None,
                start_seconds: 0.0,
            });
            let resolve = |engine: &mut Engine| {
                let stream = fake.stream(&vid('A'));
                engine.on_resolved(Resolved {
                    generation: engine.generation,
                    result: Ok(stream),
                });
            };
            if link_first {
                resolve(engine);
            }
            // The list doesn't hold the song playing, so it goes first as a bare id.
            engine.on_load(Ok(page("BCD", None)));
            if !link_first {
                resolve(engine);
            }
            let want = meta(&vid('A'));
            let song = &engine.queue.current().unwrap().song;
            assert_eq!(song.video_id, vid('A'));
            assert_eq!(song.title, want.title, "link first: {link_first}");
            assert_eq!(song.artists, vec![want.artist.clone()]);
            assert_eq!(song.thumbnail, want.thumbnail);
            assert_eq!(song.length_seconds, want.length_seconds);
        }
    }

    #[tokio::test]
    async fn a_shuffled_list_play_with_no_song_picked_starts_at_random() {
        let server = server().await;
        let fake = Arc::new(Fake {
            base: server.base.clone(),
            delays: HashMap::new(),
            failures: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        let mut built = engine_for(&server, fake, Arc::default(), true, false);
        let engine = &mut built.engine;
        engine.queue = Queue::with_seed(3);
        engine.handle(EngineCmd::Shuffle(true));
        let mut play = |index: Option<usize>| {
            engine.handle(EngineCmd::Play {
                video_id: None,
                playlist_id: Some("PLlist".into()),
                index,
                params: None,
                start_seconds: 0.0,
            });
            engine.on_load(Ok(page("ABCDEFGH", None)));
            engine.queue.current().unwrap().song.video_id.clone()
        };
        let mut starts = std::collections::HashSet::new();
        for _ in 0..30 {
            starts.insert(play(None));
        }
        assert!(starts.len() >= 4, "random starts: {starts:?}");
        // A song the play picks still starts there.
        for _ in 0..5 {
            assert_eq!(play(Some(2)), vid('C'));
        }
    }

    #[tokio::test]
    async fn queue_event_on_every_change() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        let q = loop {
            let q = r.until_queue().await;
            if q.items.len() == 3 {
                break q;
            }
        };
        assert_eq!(q.current_id, Some(id_of(&q, 'A')));
        r.until_song(&vid('A'), PlayState::Playing).await;

        r.send(EngineCmd::QueueAdd {
            added: oneshot::channel().0,
            songs: vec![song('D')],
            at: AddAt::End,
        })
        .await;
        let q = r.until_queue().await;
        assert_eq!(q.items.len(), 4);
        let d = id_of(&q, 'D');
        r.send(EngineCmd::QueueMove { id: d, index: 1 }).await;
        assert_eq!(r.until_queue().await.items[1].id, d);
        r.send(EngineCmd::QueueRemove(d)).await;
        assert_eq!(r.until_queue().await.items.len(), 3);
        r.send(EngineCmd::Shuffle(true)).await;
        assert!(r.until_queue().await.shuffle);
        r.send(EngineCmd::Repeat(Repeat::All)).await;
        assert_eq!(r.until_queue().await.repeat, Repeat::All);
        let c = id_of(&q, 'C');
        r.send(EngineCmd::QueueJump(c)).await;
        assert_eq!(r.until_queue().await.current_id, Some(c));
        r.send(EngineCmd::Next).await;
        assert_ne!(r.until_queue().await.current_id, Some(c));
        r.send(EngineCmd::Previous).await;
        assert_eq!(r.until_queue().await.current_id, Some(c));
        let status = r.status().await;
        assert!(status.shuffle);
        assert_eq!(status.repeat, Repeat::All);
    }

    /// Every queue event carries a revision one higher than the last (ruling P16), and
    /// `QueueGet` answers with the newest one: a widget that gets an older queue line after a
    /// newer one (a buffered event after `watch`, or an event after a `queue.get` reply) can
    /// tell and drop it.
    #[tokio::test]
    async fn queue_events_carry_a_rising_revision() {
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        let mut revs = Vec::new();
        let q = loop {
            let q = r.until_queue().await;
            revs.push(q.rev);
            if q.items.len() == 3 {
                break q;
            }
        };
        r.send(EngineCmd::QueueAdd {
            added: oneshot::channel().0,
            songs: vec![song('D')],
            at: AddAt::End,
        })
        .await;
        revs.push(r.until_queue().await.rev);
        r.send(EngineCmd::QueueRemove(id_of(&q, 'B'))).await;
        let last = r.until_queue().await;
        revs.push(last.rev);
        assert!(revs[0] > 0, "the first event is not rev 0: {revs:?}");
        for pair in revs.windows(2) {
            assert_eq!(pair[1], pair[0] + 1, "{revs:?}");
        }
        // The reply holds the same queue under the same revision as the newest event.
        let now = r.queue().await;
        assert_eq!(now.rev, last.rev);
        assert_eq!(now.items, last.items);
    }

    #[tokio::test]
    async fn seek_sets_seeked_flag() {
        let mut r = rig(Setup::default()).await;
        r.play("AAAAAAAAAAA").await;
        r.until(PlayState::Playing).await;
        // A tick is not a seek.
        loop {
            if let EngineEvent::Position { seeked, .. } = r.next().await {
                assert!(!seeked);
                break;
            }
        }
        r.send(EngineCmd::Seek(0.5)).await;
        loop {
            if let EngineEvent::Position { seconds, seeked } = r.next().await {
                assert_eq!(seconds, 0.5);
                assert!(seeked);
                break;
            }
        }
    }

    #[tokio::test]
    async fn position_kept_after_mid_song_error() {
        let server = server().await;
        let fake = Arc::new(Fake {
            base: server.base.clone(),
            delays: HashMap::new(),
            failures: HashMap::new(),
            calls: Mutex::new(Vec::new()),
            known: Mutex::new(Vec::new()),
        });
        let Built { mut engine, .. } =
            engine_for(&server, fake.clone(), Arc::default(), false, false);
        engine.handle(EngineCmd::Play {
            video_id: Some("AAAAAAAAAAA".into()),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        engine.on_resolved(Resolved {
            generation: engine.generation,
            result: Ok(fake.stream("AAAAAAAAAAA")),
        });
        engine.on_audio(AudioEvent::Loading);
        engine.on_audio(AudioEvent::Started);
        // The song plays in real time for a while, then the download fails for good.
        tokio::time::sleep(Duration::from_millis(600)).await;
        engine.on_audio(AudioEvent::Error(Error::StreamFailed("x".into())));
        let at = engine.snapshot().position;
        assert_eq!(engine.status.state, PlayState::Stopped);
        assert!(at > 0.3, "the position is kept: {at}");
        // A play goes on from there, not from the start.
        engine.handle(EngineCmd::Play {
            video_id: None,
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        assert_eq!(engine.status.state, PlayState::Buffering);
        assert_eq!(engine.status.video_id.as_deref(), Some("AAAAAAAAAAA"));
        assert!(
            (engine.status.position - at).abs() < 1e-9,
            "{}",
            engine.status.position
        );
        assert!((engine.start_seconds - at).abs() < 1e-9);
    }

    /// A writer that keeps every snapshot it is asked to save, in memory.
    fn recorder() -> (Writer, Arc<Mutex<Vec<Saved>>>) {
        let saves = Arc::new(Mutex::new(Vec::new()));
        let log = saves.clone();
        let writer = Writer::with(Box::new(move |s| {
            log.lock().unwrap().push(s.clone());
            Ok(())
        }));
        (writer, saves)
    }

    /// Waits (real time, blocking: the writer is a thread of its own) until `saves` holds
    /// `n` snapshots, then a little longer to be sure no more come.
    fn saves_settle(saves: &Mutex<Vec<Saved>>, n: usize) -> usize {
        let t = std::time::Instant::now();
        while saves.lock().unwrap().len() < n && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(30));
        saves.lock().unwrap().len()
    }

    /// The next event, failing after 30 s of real time; for paused-clock tests.
    async fn next_real(r: &mut Rig, bark: &mut oneshot::Receiver<()>) -> EngineEvent {
        tokio::select! {
            e = r.events.recv() => e.unwrap(),
            _ = bark => panic!("no event within 30 s of real time"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn writes_every_30_s_only_while_playing() {
        let (writer, saves) = recorder();
        let mut r = rig(Setup {
            writer: Some(writer),
            ..Setup::default()
        })
        .await;
        let (_dog, mut bark) = watchdog(Duration::from_secs(30));
        r.play("AAAAAAAAAAA").await;
        loop {
            if let EngineEvent::State(s) = next_real(&mut r, &mut bark).await
                && s.state == PlayState::Playing
            {
                break;
            }
        }
        // The play itself (a new queue) was saved.
        let base = saves_settle(&saves, 1);
        assert!(base >= 1, "a play's new queue is saved");
        // 29 seconds of play: no save. (The 2 s fixture plays in real time; these ticks are
        // on the paused clock, so they take no real time.)
        let mut ticks = 0;
        while ticks < 29 {
            if let EngineEvent::Position { .. } = next_real(&mut r, &mut bark).await {
                ticks += 1;
            }
        }
        assert_eq!(saves_settle(&saves, base), base, "nothing before 30 s");
        while ticks < 30 {
            if let EngineEvent::Position { .. } = next_real(&mut r, &mut bark).await {
                ticks += 1;
            }
        }
        assert_eq!(saves_settle(&saves, base + 1), base + 1, "one at 30 s");
        // Pause saves once; then no timer and no more saves, however long it stays paused.
        r.send(EngineCmd::Pause).await;
        loop {
            if let EngineEvent::State(s) = next_real(&mut r, &mut bark).await
                && s.state == PlayState::Paused
            {
                break;
            }
        }
        assert_eq!(saves_settle(&saves, base + 2), base + 2, "pause saves");
        let paused_at = saves.lock().unwrap().last().unwrap().position;
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(
            saves_settle(&saves, base + 2),
            base + 2,
            "none while paused"
        );
        assert_eq!(saves.lock().unwrap().last().unwrap().position, paused_at);
        // A seek, a volume change and a queue change are each saved. (Each followed by a
        // status round trip: `saves_settle` blocks this thread, which the engine shares.)
        // (A seek and a volume change wait out `SAVE_DEBOUNCE` first.)
        r.send(EngineCmd::Seek(0.5)).await;
        tokio::time::sleep(SAVE_DEBOUNCE + Duration::from_millis(100)).await;
        r.status().await;
        assert_eq!(saves_settle(&saves, base + 3), base + 3, "seek saves");
        assert_eq!(saves.lock().unwrap().last().unwrap().position, 0.5);
        r.send(EngineCmd::Volume(0.25)).await;
        tokio::time::sleep(SAVE_DEBOUNCE + Duration::from_millis(100)).await;
        r.status().await;
        assert_eq!(saves_settle(&saves, base + 4), base + 4, "volume saves");
        r.send(EngineCmd::QueueAdd {
            added: oneshot::channel().0,
            songs: vec![song('B')],
            at: AddAt::End,
        })
        .await;
        r.status().await;
        assert_eq!(
            saves_settle(&saves, base + 5),
            base + 5,
            "queue change saves"
        );
        let last = saves.lock().unwrap().last().unwrap().clone();
        assert_eq!(last.volume, 0.25);
        assert_eq!(last.queue.len(), 2);
    }

    /// A volume drag, a run of seeks, mute and shuffle/repeat toggles are saved once their
    /// burst has settled (2 s after the last), not once each: 20 volume changes in a second are
    /// one rewrite of state.json (two fsyncs), not 20. A pause (or stop, quit, song change)
    /// still saves at once, and takes the pending changes with it.
    #[tokio::test(start_paused = true)]
    async fn a_burst_of_volume_changes_is_one_save() {
        let (writer, saves) = recorder();
        let mut r = rig(Setup {
            writer: Some(writer),
            ..Setup::default()
        })
        .await;
        let (_dog, mut bark) = watchdog(Duration::from_secs(30));
        r.play("AAAAAAAAAAA").await;
        loop {
            if let EngineEvent::State(s) = next_real(&mut r, &mut bark).await
                && s.state == PlayState::Playing
            {
                break;
            }
        }
        let base = saves_settle(&saves, 1);
        for i in 0..20 {
            r.send(EngineCmd::Volume(0.1 + 0.04 * i as f32)).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        r.status().await;
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            saves.lock().unwrap().len(),
            base,
            "nothing while it goes on"
        );
        tokio::time::sleep(SAVE_DEBOUNCE + Duration::from_millis(100)).await;
        r.status().await;
        assert_eq!(
            saves_settle(&saves, base + 1),
            base + 1,
            "one save for the whole burst"
        );
        let last = saves.lock().unwrap().last().unwrap().clone();
        assert!(
            (last.volume - 0.86).abs() < 1e-4,
            "the last value: {}",
            last.volume
        );
        // A burst of toggles that ends in a pause: the pause saves at once, with them in it,
        // and the timer they started has nothing left to save.
        r.send(EngineCmd::Shuffle(true)).await;
        r.send(EngineCmd::Volume(0.3)).await;
        r.send(EngineCmd::Pause).await;
        loop {
            if let EngineEvent::State(s) = next_real(&mut r, &mut bark).await
                && s.state == PlayState::Paused
            {
                break;
            }
        }
        assert_eq!(saves_settle(&saves, base + 2), base + 2, "the pause saves");
        let last = saves.lock().unwrap().last().unwrap().clone();
        assert!(last.shuffle && (last.volume - 0.3).abs() < 1e-4);
        tokio::time::sleep(SAVE_DEBOUNCE * 3).await;
        r.status().await;
        assert_eq!(
            saves_settle(&saves, base + 3),
            base + 2,
            "no second save from the settled timer"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn restart_resumes_paused_near_position() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            writer: Some(Writer::spawn(dir.path().to_path_buf())),
            ..Setup::default()
        })
        .await;
        let (_dog, mut bark) = watchdog(Duration::from_secs(30));
        a.play_list("PLlist", Some(1)).await;
        loop {
            if let EngineEvent::State(s) = next_real(&mut a, &mut bark).await
                && s.state == PlayState::Playing
                && s.video_id == Some(vid('B'))
            {
                break;
            }
        }
        // Let the song really play a little (real time: the audio thread's clock).
        std::thread::sleep(Duration::from_millis(300));
        // 30 s of play on the paused clock: the periodic save is the one a crash relies on.
        let mut ticks = 0;
        while ticks < 30 {
            if let EngineEvent::Position { .. } = next_real(&mut a, &mut bark).await {
                ticks += 1;
            }
        }
        let t = std::time::Instant::now();
        loop {
            if let Some(s) = crate::state::load(dir.path())
                && s.position > 0.0
            {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(3), "the 30 s save");
            std::thread::sleep(Duration::from_millis(5));
        }
        let playing_at = a.status().await.position;
        // A crash, not a quit: no last save.
        a.task.abort();
        let _ = a.task.await;
        let saved = crate::state::load(dir.path()).unwrap();
        assert!(saved.position > 0.0);
        assert!(
            playing_at - saved.position < 30.0,
            "within 30 s of where it was"
        );
        assert_eq!(saved.queue[saved.current_index].video_id, vid('B'));

        // The new engine: B, paused at the saved second, nothing fetched or downloading.
        let loaded = saved.clone();
        let mut b = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            saved: Some(loaded),
            ..Setup::default()
        })
        .await;
        let s = b.status().await;
        assert_eq!(s.state, PlayState::Paused);
        assert_eq!(s.video_id, Some(vid('B')));
        assert_eq!(s.position, saved.position);
        assert_eq!(s.meta.as_ref().map(|m| m.title.as_str()), Some("Title B"));
        let q = b.queue().await;
        let ids: Vec<_> = q.items.iter().map(|i| i.song.video_id.clone()).collect();
        assert_eq!(ids, [vid('A'), vid('B'), vid('C')]);
        assert_eq!(q.current_id, Some(id_of(&q, 'B')));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(b.calls().is_empty(), "no link fetched before play");
        assert!(b.started().is_empty(), "no download before play");
        assert!(
            b.source.requests().is_empty(),
            "no queue request before play"
        );

        // Play with no id picks up there.
        let (_dog, mut bark) = watchdog(Duration::from_secs(30));
        b.send(EngineCmd::Play {
            video_id: None,
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        })
        .await;
        let mut first = None;
        loop {
            if let EngineEvent::State(s) = next_real(&mut b, &mut bark).await {
                first.get_or_insert(s.clone());
                if s.state == PlayState::Playing {
                    break;
                }
            }
        }
        let first = first.unwrap();
        assert_eq!(first.state, PlayState::Buffering);
        assert_eq!(first.video_id, Some(vid('B')));
        assert_eq!(first.position, saved.position, "starts at the saved second");
        assert_eq!(b.started()[0], vid('B'));
    }

    #[tokio::test]
    async fn a_seek_before_the_first_play_moves_the_start() {
        let saved = Saved {
            queue: vec![song('A')],
            position: 0.2,
            ..Saved::default()
        };
        let mut r = rig(Setup {
            saved: Some(saved),
            ..Setup::default()
        })
        .await;
        r.send(EngineCmd::Seek(1.0)).await;
        let s = r.status().await;
        assert_eq!((s.state, s.position), (PlayState::Paused, 1.0));
        assert!(r.calls().is_empty());
        // Toggle plays it too, from the new second.
        r.send(EngineCmd::Toggle).await;
        let s = states(&r.until(PlayState::Playing).await);
        assert_eq!(s[0].state, PlayState::Buffering);
        assert_eq!(s[0].position, 1.0);
    }

    #[tokio::test]
    async fn a_resumed_radio_keeps_refilling() {
        let saved = Saved {
            queue: vec![song('A'), song('B')],
            source_playlist: Some(radio_of('A')),
            continuation: Some("CONT9".into()),
            volume: 0.3,
            repeat: Repeat::Off,
            ..Saved::default()
        };
        let mut r = rig(Setup {
            pages: vec![ok("CONT9", 0, "CD", Some("CONT10"))],
            saved: Some(saved),
            ..Setup::default()
        })
        .await;
        assert_eq!(r.status().await.volume, 0.3);
        eventually("the restored volume reaches the output", || {
            r.stats.volume() == 0.3
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(r.source.requests().is_empty(), "nothing asked before play");
        r.send(EngineCmd::Toggle).await;
        r.until(PlayState::Playing).await;
        let t = std::time::Instant::now();
        let q = loop {
            let q = r.queue().await;
            if q.items.len() == 4 || t.elapsed() > Duration::from_secs(3) {
                break q;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let ids: Vec<_> = q.items.iter().map(|i| i.song.video_id.clone()).collect();
        assert_eq!(ids, [vid('A'), vid('B'), vid('C'), vid('D')]);
        // The radio's own next page, not a new radio of the last song.
        assert_eq!(
            r.source.requests()[0],
            NextRequest {
                continuation: Some("CONT9".into()),
                ..NextRequest::default()
            }
        );
    }

    #[tokio::test]
    async fn previous_on_a_restored_song() {
        let long_b = SongItem {
            length_seconds: 300,
            ..song('B')
        };
        let saved = Saved {
            queue: vec![song('A'), long_b],
            current_index: 1,
            position: 100.0,
            ..Saved::default()
        };
        let r = rig(Setup {
            saved: Some(saved.clone()),
            ..Setup::default()
        })
        .await;
        // Over 3 s in: back to its start, still paused, still not loaded.
        r.send(EngineCmd::Previous).await;
        let s = r.status().await;
        assert_eq!(
            (s.state, s.video_id.clone(), s.position),
            (PlayState::Paused, Some(vid('B')), 0.0)
        );
        assert!(r.calls().is_empty());
        // Under 3 s in: the song before, which (like Next) plays.
        r.send(EngineCmd::Previous).await;
        let s = r.status().await;
        assert_eq!(s.video_id, Some(vid('A')));
        assert_ne!(s.state, PlayState::Paused);
    }

    #[tokio::test]
    async fn quit_writes_a_last_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "ABC", None)],
            writer: Some(Writer::spawn(dir.path().to_path_buf())),
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", Some(2)).await;
        r.until_song(&vid('C'), PlayState::Playing).await;
        r.send(EngineCmd::Shuffle(true)).await;
        r.send(EngineCmd::Repeat(Repeat::All)).await;
        r.send(EngineCmd::Pause).await;
        r.until(PlayState::Paused).await;
        let at = r.status().await.position;
        r.send(EngineCmd::Quit).await;
        tokio::time::timeout(Duration::from_secs(5), r.task)
            .await
            .unwrap()
            .unwrap();
        // Written before `run` returned: no waiting for the writer here.
        let s = crate::state::load(dir.path()).unwrap();
        assert_eq!(s.version, crate::state::VERSION);
        assert_eq!(s.queue[s.current_index].video_id, vid('C'));
        assert!((s.position - at).abs() < 0.05, "{} vs {at}", s.position);
        assert!(s.shuffle);
        assert_eq!(s.repeat, Repeat::All);
        assert_eq!(s.source_playlist.as_deref(), Some("PLlist"));
        // The current song first in the shuffled order; the original order kept.
        assert_eq!(s.current_index, 0);
        let original: Vec<String> = s
            .original_order
            .unwrap()
            .iter()
            .map(|&p| s.queue[p].video_id.clone())
            .collect();
        assert_eq!(original, [vid('A'), vid('B'), vid('C')]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_disk_holds_quit_for_2_s_at_most() {
        let gate = Arc::new((Mutex::new(true), std::sync::Condvar::new()));
        let held = gate.clone();
        let writer = Writer::with(Box::new(move |_| {
            let mut shut = held.0.lock().unwrap();
            while *shut {
                shut = held.1.wait(shut).unwrap();
            }
            Ok(())
        }));
        let r = rig(Setup {
            writer: Some(writer),
            ..Setup::default()
        })
        .await;
        r.send(EngineCmd::Volume(0.5)).await;
        let t = Instant::now();
        r.send(EngineCmd::Quit).await;
        r.task.await.unwrap();
        assert_eq!(t.elapsed(), Duration::from_secs(2));
        *gate.0.lock().unwrap() = false;
        gate.1.notify_all();
    }

    /// Every string in a JSON value, with the key it sits under.
    fn strings<'a>(v: &'a serde_json::Value, key: &'a str, out: &mut Vec<(&'a str, &'a str)>) {
        match v {
            serde_json::Value::String(s) => out.push((key, s)),
            serde_json::Value::Array(a) => a.iter().for_each(|x| strings(x, key, out)),
            serde_json::Value::Object(o) => o.iter().for_each(|(k, x)| strings(x, k, out)),
            _ => {}
        }
    }

    #[tokio::test]
    async fn no_url_or_cookie_in_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "AB", Some("CONTX"))],
            writer: Some(Writer::spawn(dir.path().to_path_buf())),
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        let link = format!(
            "{}:{}",
            r.server.base.host_str().unwrap(),
            r.server.base.port().unwrap()
        );
        r.send(EngineCmd::Quit).await;
        r.task.await.unwrap();
        let text = std::fs::read_to_string(dir.path().join(crate::state::FILE_NAME)).unwrap();
        // The song's link (on the test server) went nowhere near the file.
        assert!(
            !text.contains(&link) && !text.contains("127.0.0.1"),
            "{text}"
        );
        let lower = text.to_lowercase();
        for word in [
            "googlevideo",
            "cookie",
            "sapisid",
            "__secure",
            "authorization",
            "signature",
            "expire",
        ] {
            assert!(!lower.contains(word), "{word} in {text}");
        }
        // The only links are thumbnails, on an allowed https host.
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut all = Vec::new();
        strings(&v, "", &mut all);
        for (key, s) in all {
            if s.contains("://") || s.starts_with("//") {
                assert_eq!(key, "thumbnail", "{s}");
                let u = Url::parse(s).unwrap();
                assert!(crate::net::allowed_host(&u), "{s}");
            }
        }
    }

    // ---- Like, dislike and mute (step 3) ----

    use LikeStatus::{Dislike, Like};

    /// Sends a like and waits for its answer.
    async fn like(r: &Rig, video_id: Option<&str>, status: LikeStatus) -> Result<(), Error> {
        let (reply, answer) = oneshot::channel();
        r.send(EngineCmd::Like {
            video_id: video_id.map(String::from),
            status,
            reply,
        })
        .await;
        answer.await.unwrap()
    }

    /// Events up to and including the first state that `want` holds for.
    async fn until_state(r: &mut Rig, want: impl Fn(&Status) -> bool) -> Vec<EngineEvent> {
        let mut seen = Vec::new();
        loop {
            let e = r.next().await;
            let done = matches!(&e, EngineEvent::State(s) if want(s));
            seen.push(e);
            if done {
                return seen;
            }
        }
    }

    /// Every event already sent and not yet read.
    fn drain(r: &mut Rig) -> Vec<EngineEvent> {
        std::iter::from_fn(|| r.events.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn like_by_video_id() {
        // Review Focus 4: a song that isn't playing (a row in a list) is liked by its id,
        // whether anything plays or not.
        let mut r = rig(Setup::default()).await;
        assert_eq!(like(&r, Some(&vid('B')), Like).await, Ok(()));
        r.play(&vid('A')).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        assert_eq!(like(&r, Some(&vid('C')), Dislike).await, Ok(()));
        assert_eq!(r.source.liked(), [(vid('B'), Like), (vid('C'), Dislike)]);
        // Not the song playing: its status is untouched.
        let s = r.status().await;
        assert_eq!(s.video_id, Some(vid('A')));
        assert_eq!(s.liked, None);
        // A malformed id is refused before anything is sent.
        assert!(matches!(
            like(&r, Some("../x"), Like).await,
            Err(Error::BadRequest(_))
        ));
        assert_eq!(r.source.liked().len(), 2);
        no_errors(&drain(&mut r));
    }

    #[tokio::test]
    async fn like_current_updates_status() {
        let mut r = rig(Setup::default()).await;
        r.play(&vid('A')).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        assert_eq!(like(&r, None, Like).await, Ok(()));
        assert_eq!(r.source.liked(), [(vid('A'), Like)]);
        // At once, as soon as YouTube took it: the status, and a state event for the widgets.
        assert_eq!(r.status().await.liked, Some(Like));
        until_state(&mut r, |s| s.liked == Some(Like)).await;
        // A refused like changes nothing, and is the asker's news alone: no error event.
        *r.source.like_fails.lock().unwrap() = Some(Error::SignedOut);
        assert_eq!(like(&r, None, Dislike).await, Err(Error::SignedOut));
        assert_eq!(r.status().await.liked, Some(Like));
        no_errors(&drain(&mut r));
    }

    #[tokio::test]
    async fn like_without_song_needs_id() {
        let mut r = rig(Setup::default()).await;
        assert!(matches!(
            like(&r, None, Like).await,
            Err(Error::BadRequest(_))
        ));
        assert!(r.source.liked().is_empty());
        // Nothing broadcast: the refusal is the asker's alone.
        assert!(drain(&mut r).is_empty());
    }

    #[tokio::test]
    async fn liked_comes_from_next_answer() {
        // A song played by id: its radio's `next` names it, so that answer's like button is
        // read, and no request of its own is made (ruling P1).
        let mut radio = page("AB", None);
        radio.like = Some(Dislike);
        let mut r = rig(Setup {
            pages: vec![(radio_of('A'), 0, Ok(radio))],
            ..Setup::default()
        })
        .await;
        r.play(&vid('A')).await;
        until_state(&mut r, |s| {
            s.video_id == Some(vid('A'))
                && s.state == PlayState::Playing
                && s.liked == Some(Dislike)
        })
        .await;
        assert!(r.source.lookups().is_empty());

        // A list played from its start names no song: the song's status is asked for once,
        // when it starts, and kept for it.
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "CD", None)],
            statuses: vec![(vid('C'), 0, Ok(Some(Like)))],
            ..Setup::default()
        })
        .await;
        r.play_list("PLlist", None).await;
        until_state(&mut r, |s| {
            s.video_id == Some(vid('C')) && s.liked == Some(Like)
        })
        .await;
        // The next song (gapless) has its own, unknown here: null.
        let seen = r.until_song(&vid('D'), PlayState::Playing).await;
        assert_eq!(states(&seen).last().unwrap().liked, None);
        // Back to the first: known already, so no second request for it.
        r.send(EngineCmd::Previous).await;
        until_state(&mut r, |s| {
            s.video_id == Some(vid('C')) && s.liked == Some(Like)
        })
        .await;
        r.until_song(&vid('C'), PlayState::Playing).await;
        assert_eq!(r.source.lookups(), [vid('C'), vid('D')]);
        // A song whose status stayed unknown is asked again when it starts again.
        r.send(EngineCmd::Next).await;
        r.until_song(&vid('D'), PlayState::Playing).await;
        assert_eq!(r.source.lookups(), [vid('C'), vid('D'), vid('D')]);
    }

    /// What the engine's per-song cache knows of a song's Lyrics tab: `None` unknown,
    /// `Some(None)` known to have none.
    async fn lyrics_tab(r: &Rig, video_id: &str) -> Option<Option<String>> {
        let (reply, rx) = oneshot::channel();
        r.send(EngineCmd::LyricsTab {
            video_id: video_id.into(),
            reply,
        })
        .await;
        rx.await.unwrap().map(|k| k.page)
    }

    /// Task 6 (ruling P6's carry): every `next` read for a song's like status also yields its
    /// Lyrics tab, kept with the status, so lyrics for the song need no `next` of their own;
    /// and a `next` the lyrics had to make gives the like status too.
    #[tokio::test]
    async fn the_lyrics_tab_is_kept_with_the_like_status() {
        // The like lookup's answer (a list's song, which its queue fetch didn't name).
        let mut r = rig(Setup {
            pages: vec![ok("PLlist", 0, "CD", None)],
            statuses: vec![(vid('C'), 0, Ok(Some(Like)))],
            tabs: vec![(vid('C'), "MPLYtfake_C".into())],
            ..Setup::default()
        })
        .await;
        assert_eq!(lyrics_tab(&r, &vid('C')).await, None);
        r.play_list("PLlist", None).await;
        until_state(&mut r, |s| {
            s.video_id == Some(vid('C')) && s.liked == Some(Like)
        })
        .await;
        assert_eq!(
            lyrics_tab(&r, &vid('C')).await,
            Some(Some("MPLYtfake_C".into()))
        );
        // D's lookup finds no tab: known to have none.
        r.until_song(&vid('D'), PlayState::Playing).await;
        let t = std::time::Instant::now();
        while lyrics_tab(&r, &vid('D')).await.is_none() {
            assert!(t.elapsed() < Duration::from_secs(3), "D's lookup");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(lyrics_tab(&r, &vid('D')).await, Some(None));

        // A queue whose request named the song: its answer carries the tab (ruling P1).
        // (With its like status too, so no lookup of A's own is made.)
        let mut radio = page("AB", None);
        radio.like = Some(Like);
        radio.lyrics_tab = Some("MPLYtfake_A".into());
        let mut r = rig(Setup {
            pages: vec![(radio_of('A'), 0, Ok(radio))],
            ..Setup::default()
        })
        .await;
        r.play(&vid('A')).await;
        until_state(&mut r, |s| {
            s.video_id == Some(vid('A')) && s.liked == Some(Like)
        })
        .await;
        assert_eq!(
            lyrics_tab(&r, &vid('A')).await,
            Some(Some("MPLYtfake_A".into()))
        );
        assert!(r.source.lookups().is_empty());

        // A `next` the lyrics made: its tab is kept, and its like status serves the song's
        // next start with no lookup.
        r.send(EngineCmd::LearnSong {
            video_id: vid('E'),
            next: SongNext {
                like: Some(Dislike),
                lyrics_tab: Some("MPLYtfake_E".into()),
                related_tab: None,
            },
        })
        .await;
        assert_eq!(
            lyrics_tab(&r, &vid('E')).await,
            Some(Some("MPLYtfake_E".into()))
        );
        let lookups = r.source.lookups();
        r.send(EngineCmd::QueueAdd {
            songs: vec![song('E')],
            at: AddAt::Next,
            added: oneshot::channel().0,
        })
        .await;
        r.send(EngineCmd::Next).await;
        until_state(&mut r, |s| {
            s.video_id == Some(vid('E')) && s.liked == Some(Dislike)
        })
        .await;
        assert_eq!(r.source.lookups(), lookups);
    }

    #[tokio::test]
    async fn a_late_like_status_is_dropped() {
        // The first song's lookup is still on its way when the user moves on: it is dropped
        // (aborted while it waits), and nothing of it reaches the new song. Gated, not timed:
        // the test waits for the old lookup to end, not for a guess at how long it takes.
        let mut r = rig(Setup {
            statuses: vec![(vid('A'), 0, Ok(Some(Like)))],
            ..Setup::default()
        })
        .await;
        let a = lookup_key(&vid('A'));
        let gate = r.source.hold(a.clone());
        r.play(&vid('A')).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        eventually("A's lookup waits", || r.source.entered(&a)).await;
        r.play(&vid('B')).await;
        r.until_song(&vid('B'), PlayState::Playing).await;
        eventually("A's lookup is dropped", || r.source.ended(&a)).await;
        eventually("B's lookup", || r.source.lookups().len() == 2).await;
        let seen = drain(&mut r);
        assert!(states(&seen).iter().all(|s| s.liked.is_none()), "{seen:?}");
        let s = r.status().await;
        assert_eq!(s.video_id, Some(vid('B')));
        assert_eq!(s.liked, None);
        assert_eq!(r.source.lookups(), [vid('A'), vid('B')]);
        // Not kept for the first song either: played again, it asks again (and shows the
        // answer to that).
        gate.add_permits(1);
        r.play(&vid('A')).await;
        until_state(&mut r, |s| {
            s.video_id == Some(vid('A')) && s.liked == Some(Like)
        })
        .await;
        assert_eq!(r.source.lookups(), [vid('A'), vid('B'), vid('A')]);
    }

    #[tokio::test]
    async fn a_like_status_answered_for_an_older_song_is_dropped() {
        // The other way an old answer can come: already sent when the song changed. Its
        // generation is old, so the status is neither shown nor kept; the Lyrics tab is the
        // song's whatever plays now, so that is kept.
        let (mut built, _server) = idle_engine().await;
        let mut events = built.events.subscribe();
        let engine = &mut built.engine;
        engine.handle(EngineCmd::Play {
            video_id: Some(vid('A')),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        let old = engine.liked_generation;
        engine.handle(EngineCmd::Play {
            video_id: Some(vid('B')),
            playlist_id: None,
            index: None,
            params: None,
            start_seconds: 0.0,
        });
        while events.try_recv().is_ok() {}
        engine.on_like_news(LikeNews::Looked {
            generation: old,
            video_id: vid('A'),
            result: Ok(SongNext {
                like: Some(Like),
                lyrics_tab: Some("MPLYtfake_A".into()),
                related_tab: None,
            }),
        });
        assert_eq!(engine.status.liked, None);
        assert_eq!(engine.likes.get(&vid('A')), None);
        assert_eq!(
            engine.likes.tab(&vid('A')).map(|t| t.page),
            Some(Some("MPLYtfake_A".into()))
        );
        assert!(events.try_recv().is_err(), "no state event");
    }

    /// Sends a like without waiting: its answer comes on the receiver.
    async fn send_like(r: &Rig, status: LikeStatus) -> oneshot::Receiver<Result<(), Error>> {
        let (reply, answer) = oneshot::channel();
        r.send(EngineCmd::Like {
            video_id: None,
            status,
            reply,
        })
        .await;
        answer
    }

    #[tokio::test]
    async fn the_last_like_request_wins() {
        // Two likes on one song, both on their way: the status shown is the one the user
        // asked for last, whichever answer comes back last.
        let mut r = rig(Setup::default()).await;
        r.play(&vid('A')).await;
        r.until_song(&vid('A'), PlayState::Playing).await;

        // The older answer lands last: it is not shown.
        let held = like_key(&vid('A'), Like);
        let gate = r.source.hold(held.clone());
        let first = send_like(&r, Like).await;
        eventually("the like waits", || r.source.entered(&held)).await;
        assert_eq!(like(&r, None, Dislike).await, Ok(()));
        assert_eq!(r.status().await.liked, Some(Dislike));
        gate.add_permits(1);
        // Its asker still hears that YouTube took it.
        assert_eq!(first.await.unwrap(), Ok(()));
        assert_eq!(r.status().await.liked, Some(Dislike));

        // The older answer lands first: not shown either, as a newer request is on its way;
        // then the newer one's is.
        let older = like_key(&vid('A'), Like);
        let newer = like_key(&vid('A'), LikeStatus::Indifferent);
        let older_gate = r.source.hold(older.clone());
        let newer_gate = r.source.hold(newer.clone());
        let a = send_like(&r, Like).await;
        eventually("the older like waits", || {
            r.source
                .entered
                .lock()
                .unwrap()
                .iter()
                .filter(|k| **k == older)
                .count()
                == 2
        })
        .await;
        let b = send_like(&r, LikeStatus::Indifferent).await;
        eventually("the newer like waits", || r.source.entered(&newer)).await;
        older_gate.add_permits(1);
        assert_eq!(a.await.unwrap(), Ok(()));
        assert_eq!(r.status().await.liked, Some(Dislike));
        newer_gate.add_permits(1);
        assert_eq!(b.await.unwrap(), Ok(()));
        assert_eq!(r.status().await.liked, Some(LikeStatus::Indifferent));
        until_state(&mut r, |s| s.liked == Some(LikeStatus::Indifferent)).await;
        let seen = drain(&mut r);
        assert!(
            states(&seen).iter().all(|s| s.liked != Some(Like)),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn a_like_on_its_way_is_dropped_at_quit() {
        let r = rig(Setup::default()).await;
        r.play(&vid('A')).await;
        let held = like_key(&vid('A'), Like);
        r.source.hold(held.clone());
        // The song shown is set at once, so the like names it.
        let answer = send_like(&r, Like).await;
        eventually("the like waits", || r.source.entered(&held)).await;
        r.send(EngineCmd::Quit).await;
        tokio::time::timeout(Duration::from_secs(5), r.task)
            .await
            .expect("the engine stops within 5 s")
            .unwrap();
        // Aborted, not left waiting on YouTube after the engine is gone; its asker hears
        // that no answer is coming.
        eventually("the like is dropped", || r.source.ended(&held)).await;
        assert!(answer.await.is_err());
    }

    #[tokio::test]
    async fn an_output_restart_makes_no_second_like_lookup() {
        // A song with no like button for it: its one lookup came back with nothing. The
        // output's restart replays the same song, which is the same start going on, so it
        // asks again for nothing.
        let mut r = rig(Setup::default()).await;
        r.play(&vid('A')).await;
        r.until_song(&vid('A'), PlayState::Playing).await;
        let t = std::time::Instant::now();
        while lyrics_tab(&r, &vid('A')).await.is_none() {
            assert!(t.elapsed() < Duration::from_secs(3), "A's lookup");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(r.source.lookups(), [vid('A')]);
        r.stats.lose_output();
        r.until(PlayState::Playing).await;
        // A lookup started by the replay's start would be on its way by now: give it a
        // moment to show.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(r.source.lookups(), [vid('A')]);
    }

    #[test]
    fn a_fresh_no_tab_keeps_a_known_tab() {
        // A `next` that came back without the Lyrics tab (a thinner answer, or one for the
        // song in another list) says less than one that had it: the known tab stays.
        let mut likes = Likes::default();
        likes.learn_tab("A", Some("MPLYtfake_A".into()));
        likes.learn_tab("A", None);
        assert_eq!(likes.tab("A").unwrap().page, Some("MPLYtfake_A".into()));
        // A tab still replaces a tab, and "no tab" is kept for a song with none known.
        likes.learn_tab("A", Some("MPLYtfake_A2".into()));
        assert_eq!(likes.tab("A").unwrap().page, Some("MPLYtfake_A2".into()));
        likes.learn_tab("B", None);
        assert_eq!(likes.tab("B").unwrap().page, None);
        let first = likes.tab("B").unwrap().at;
        likes.learn_tab("B", None);
        assert!(likes.tab("B").unwrap().at >= first);
    }

    #[tokio::test]
    async fn mute_keeps_volume_and_restores() {
        let mut r = rig(Setup::default()).await;
        r.send(EngineCmd::Volume(0.5)).await;
        eventually("the output volume", || r.stats.volume() == 0.5).await;
        r.send(EngineCmd::Mute(true)).await;
        until_state(&mut r, |s| s.muted).await;
        eventually("the output is silent", || r.stats.volume() == 0.0).await;
        // The volume is kept, for unmuting (and MPRIS and the widgets show it).
        let s = r.status().await;
        assert!(s.muted);
        assert_eq!(s.volume, 0.5);
        r.send(EngineCmd::Mute(false)).await;
        until_state(&mut r, |s| !s.muted).await;
        eventually("the volume is back", || r.stats.volume_sets() == 3).await;
        assert_eq!(r.stats.volume(), 0.5);
        // While muted, setting the volume unmutes at the new volume: the user touched it.
        r.send(EngineCmd::Mute(true)).await;
        r.send(EngineCmd::Volume(0.7)).await;
        until_state(&mut r, |s| !s.muted && s.volume == 0.7).await;
        eventually("the new volume", || r.stats.volume() == 0.7).await;
        // Muting twice is one mute.
        r.send(EngineCmd::Mute(true)).await;
        r.send(EngineCmd::Mute(true)).await;
        r.send(EngineCmd::Mute(false)).await;
        until_state(&mut r, |s| !s.muted).await;
        // The output takes volume changes on its own thread: wait for the count, as the
        // volume read alone is already 0.7 before the mute reaches it.
        eventually("two more volume changes", || r.stats.volume_sets() == 7).await;
        assert_eq!(r.stats.volume(), 0.7);
    }

    #[tokio::test]
    async fn a_mixer_change_while_muted_unmutes() {
        let mut r = rig(Setup::default()).await;
        r.send(EngineCmd::Volume(0.5)).await;
        r.send(EngineCmd::Mute(true)).await;
        eventually("the output is silent", || r.stats.volume() == 0.0).await;
        // The user turns the stream up in a mixer: it is heard, so it is not muted any more,
        // and the mixer's volume is the volume.
        r.stats.mixer_volume(0.3);
        until_state(&mut r, |s| !s.muted && s.volume == 0.3).await;
        // And it is sent back to the output once: the mixer's change may have raced the mute
        // there (the mute's 0 landing after it), and the output must not stay silent under an
        // "unmuted" status. Last in line, this set is what the output ends at.
        eventually("the volume sent back", || r.stats.volume_sets() == 3).await;
        assert_eq!(r.stats.volume(), 0.3);
        // Even when the mixer puts it back at the volume it had.
        r.send(EngineCmd::Mute(true)).await;
        eventually("the output is silent", || r.stats.volume() == 0.0).await;
        r.stats.mixer_volume(0.3);
        until_state(&mut r, |s| !s.muted && s.volume == 0.3).await;
        eventually("the volume sent back", || r.stats.volume_sets() == 5).await;
        assert_eq!(r.stats.volume(), 0.3);
        // A mixer change while not muted is the output's own: nothing is sent back.
        r.stats.mixer_volume(0.6);
        until_state(&mut r, |s| s.volume == 0.6).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(r.stats.volume_sets(), 5);
    }

    #[tokio::test]
    async fn mute_survives_a_restart() {
        let (writer, saves) = recorder();
        let r = rig(Setup {
            writer: Some(writer),
            ..Setup::default()
        })
        .await;
        r.send(EngineCmd::Volume(0.4)).await;
        r.send(EngineCmd::Mute(true)).await;
        eventually("a muted save", || {
            saves
                .lock()
                .unwrap()
                .last()
                .is_some_and(|s| s.muted && s.volume == 0.4)
        })
        .await;
        let saved = saves.lock().unwrap().last().cloned().unwrap();
        // A new engine from that save: still silent, with the volume kept for unmuting.
        let r = rig(Setup {
            saved: Some(saved),
            ..Setup::default()
        })
        .await;
        let s = r.status().await;
        assert!(s.muted);
        assert_eq!(s.volume, 0.4);
        eventually("the output is silent", || r.stats.volume() == 0.0).await;
        r.send(EngineCmd::Mute(false)).await;
        eventually("the volume is back", || r.stats.volume() == 0.4).await;
        assert!(!r.status().await.muted);
    }

    mod ideas;
}
