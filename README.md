# ytmfast

A headless YouTube Music engine for bar widgets. It plays music straight to PipeWire and
takes commands over a local socket, with no browser running.

## Status

Step 3 is done. The engine plays YouTube Music Premium quality (Opus, about 256 kbps) with pause, seek, volume and
status over the socket and over MPRIS, and has a full queue: albums, playlists and Liked songs, a song's radio, radio
when the queue runs out, shuffle and repeat, gapless playback between songs, resume after a restart, and play history
on the account. MPRIS has next, previous, shuffle and loop too. Step 3 added browsing over the socket, in the shapes
the bar widget already reads: browse (Home, the Library, playlists, albums, artists and podcasts, page by page),
search (mixed results and the Songs, Albums and other filters), like and dislike, mute, and a song's lyrics.

Later additions, all in [docs/protocol.md](docs/protocol.md): a sleep timer (`sleep`: the music fades out over 10
seconds and pauses, after a set time or at the end of the song), `queue.clear` with `queue.undo` for 10 seconds, a
song's Related page (`related`), the Explore page (an ordinary `browse` of `FEmusic_explore`, whose buttons are
page rows), and a per-song shift for synced lyrics (`lyrics.offset`, kept in `lyrics-offsets.json` beside
`state.json`).

It is built to replace the Electron app behind a bar widget (the widget switches over in step 4), at a fraction of
the cost (full method in [docs/benchmarks.md](docs/benchmarks.md)):

| Measure | YouTube Music desktop app (Electron) | ytmfast (step 2) |
|---|---|---|
| RAM while playing | 677 MB | 45.5 MB |
| Processes | 10 | 1 |
| CPU while playing | 3.9% of one core | 0.68% |
| Time from play to sound | 2.5 s | 0.74 s |
| Extra CPU power while playing | 0.71 W | 0.10 W (measured on step 1) |

The power figure is step 1's (when the engine used 31.5 MB and 0.51% CPU); it was not measured again for step 2.
Step 3 did not change how songs play, so these are step 2's figures; its own (page load times, and memory while
browsing) are in the benchmarks file. Since 2026-12-27 YouTube's player script runs in a second process.

Coming next: **step 4, the widget.** The Omarchy bar widget switches to the engine. Its engine side is under way:
lyrics are now timed, word by word from KuGou and line by line from LRCLIB (both free, keyless services), with
YouTube Music's own plain lyrics after them. Those requests go only to `lrclib.net`, `krcs.kugou.com` and
`lyrics.kugou.com`, over https, and carry only the song's title, artists, album and length; everything else the
engine sends goes to YouTube and Google alone. See [docs/protocol.md](docs/protocol.md) (`lyrics`).

## Resume and history

The queue, the current song and the second it was at, volume, mute, shuffle and repeat are kept in
`$XDG_STATE_HOME/ytmfast/state.json` (else `~/.local/state/ytmfast/state.json`; mode 0600), so a restart comes back
to the same place, paused. That file is a list of the songs the user queued and played, so it is listening history
on disk: it holds song details and public thumbnail links, never a cookie, a session value or a stream link.
Delete it, with the engine stopped, to start fresh.

## Sign in

ytmfast reuses a sign-in the user already has: the Brave Origin browser's, or the YouTube Music desktop app's.

From Brave Origin (sign in to music.youtube.com there first; Brave Origin can stay open):

```sh
ytmfast import-session --browser brave-origin
```

It reads the first profile (`~/.config/BraveSoftware/Brave-Origin/Default`; `--profile <folder>` picks another) and
opens its cookies with the key Brave keeps in the login keyring, the item labelled "Brave Safe Storage" (an unlock
prompt may show). Brave writes new cookies to disk about every 30 seconds, so right after signing in, wait half a minute
if the import says Brave Origin isn't signed in.

From the desktop app (close it first):

```sh
ytmfast import-session
```

Either way, it first asks YouTube Music whose session it is and prints `Signed in as <name>`, so a browser signed
in to another Google account is seen at once. It refuses a profile that isn't signed in, or whose sign-in YouTube
Music no longer takes, and saves nothing when that check can't be made. Then it copies only the YouTube
sign-in cookies into the login keyring (never into a plain file) and prints how many it took, never a value. If the
engine is running, it is stopped, so the next play starts it with the new session.

YouTube can drop a copied session at any time without an error: its answers just turn into a guest's (a generic home
page, an empty library and history). The engine notices that and reports `signed_out`. When a Brave Origin profile is
there, it first reads Brave's sign-in again on its own, at most once every 10 minutes, and takes it only when it is the
same account the import saw (its YouTube channel, which two accounts can't share, unlike a name). A session imported
before this was kept has no account with it, so import it once by hand. A renewal is one line in the engine's log, never
a notice.

## Build

```sh
cargo build --release
```

Building needs Rust (CI uses the version pinned in `rust-toolchain.toml`), clang, pkg-config, and the PipeWire and libopus development files (Arch:
`pipewire` and `opus`). Running needs the same two libraries (`libpipewire-0.3.so.0` and
`libopus.so.0`). `yt-dlp` is used as a fallback for stream links when it is installed.

## Checks

`hooks/pre-push` first runs `cargo deny --workspace --locked check` (deny.toml: RustSec advisories, yanked crates, licences, wildcard and duplicate versions, and crate sources). It needs exactly the cargo-deny version `.github/workflows/deny.yml` pins (0.22.2 today): `cargo install --locked cargo-deny@0.22.2`, or Arch's package while it is that version. `.github/workflows/deny.yml` runs the same check in CI on every push and pull request, and every Monday.

`hooks/pre-push` runs the same checks as CI (`cargo fmt --check`, clippy with `-D warnings`, debug and
release `cargo test`, and the release binary size limit), and refuses to run when the Rust on the machine
is not the version pinned in `rust-toolchain.toml`. Turn it on once per clone:

```sh
git config core.hooksPath hooks
```

## Run with systemd

The engine is meant to start on demand through a systemd user socket, and to quit by itself
when idle. To install it for the current user:

```sh
cargo install --path . --root ~/.local
mkdir -p ~/.config/systemd/user
cp dist/systemd/ytmfast.socket dist/systemd/ytmfast.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now ytmfast.socket
```

The first connection to `$XDG_RUNTIME_DIR/ytmfast/socket` then starts `ytmfast daemon`. The
socket protocol is described in [docs/protocol.md](docs/protocol.md).

### Keep it running

To start the engine at login and keep it up instead (`ytmfast daemon --stay`; paused, it uses
no CPU; it takes about 10 MB when it starts and about 55 to 60 MB once it has played a song,
because it then keeps YouTube's player loaded, in a second process, so the next song starts fast), add the drop-in
and have the login target pull it in:

```sh
mkdir -p ~/.config/systemd/user/ytmfast.service.d
cp dist/systemd/ytmfast.service.d/stay.conf ~/.config/systemd/user/ytmfast.service.d/
systemctl --user daemon-reload
systemctl --user add-wants default.target ytmfast.service
systemctl --user restart ytmfast.service
```

It restarts after a crash. To undo, delete
`~/.config/systemd/user/default.target.wants/ytmfast.service` and the drop-in, then run
`systemctl --user daemon-reload`.

## Startup trace

With `YTMFAST_TRACE=1` in its environment, the engine prints one line to stderr per phase of
each play (session load, player version, player script, solver, player request, download,
decoder, output), in milliseconds since the play command. The lines name phases only, never a
link or a session value.

```sh
YTMFAST_TRACE=1 ytmfast play dQw4w9WgXcQ --null-sink --seconds 3
```

## Licence

MIT. See [LICENSE](LICENSE).
