# rget

**A simple, reliable download manager for Linux, written in Rust.**

[![CI](https://github.com/johnykvsky/rget/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/johnykvsky/rget/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
![Rust 1.95+](https://img.shields.io/badge/rust-1.95%2B-orange)
![Platform: Linux](https://img.shields.io/badge/platform-Linux-lightgrey)
![GUI: egui](https://img.shields.io/badge/GUI-egui-blue)

---

![Screenshot](rget.jpg)

rget downloads files over HTTP and HTTPS using several connections at once, survives dropped
connections, crashes and reboots without losing or corrupting data, and resumes where it
stopped. It is inspired by [uGet](https://ugetdm.com/), but deliberately smaller: it does one
job and tries to do it very well.

## Features

**Available now**

- **Multi-connection downloads.** A file is split into segments fetched in parallel (default
  4 connections, up to 16). When a connection finishes early it takes over half of the largest
  remaining piece, so one slow connection does not hold up the end of the download.
- **Crash-safe resume.** Progress is saved about once a second, and only after the data
  itself is on disk. Interrupt rget any way you like — Ctrl-C, `kill -9`, power loss — and the
  download continues from where it was, never from corrupted data.
- **Detects changed files.** On resume rget checks the server's ETag / Last-Modified
  (`If-Range`, and again in the answer). If the file changed on the server, it starts over instead of stitching old and
  new data together.
- **Automatic retries.** A connection that breaks or stalls (no data for 60 s) after
  delivering data reconnects at once and continues where it stopped. Server errors (5xx),
  rate limiting (429, honouring `Retry-After`), timeouts and connections cut right away are
  retried with exponential backoff. Errors that retrying cannot fix (404, 403, disk full…)
  stop immediately.
- **Really several connections.** rget uses HTTP/1.1, because over HTTP/2 all requests to a
  server share a single connection.
- **Never two downloads in one file.** Partial files are locked while in use, also between the
  background service and `rget get`.
- **Polite to servers.** If a server refuses extra connections, rget uses fewer. Servers that
  don't support byte ranges get a single connection.
- **Checksum verification.** `--checksum sha256=…` (also `sha1`, `md5`) verifies the finished
  file; if it doesn't match, Resume downloads it again. Without one, rget doesn't read the file again, so finishing costs nothing extra.
- **Safe filenames.** The name comes from the server (`Content-Disposition`) or the URL, is
  cleaned of path tricks (`../`), and never overwrites an existing file (`file (1).iso`).
  The server's modification time is applied to the file.
- **Custom requests.** Referer, user agent, cookies and arbitrary headers.
- **Download queue in the background.** `rget add` hands downloads to a small background
  service (started automatically) that runs a few at a time, keeps going after you close the
  terminal, and continues interrupted downloads after a restart or reboot. Downloads cut off
  by a crash or power loss come back paused: press Resume when you want them.
- **Batch add.** Paste a page, a chat message or a whole list: rget finds every link in the
  clipboard, a text file or standard input, lets you filter them (`--filter .iso`) and pick
  which to add.
- **Desktop notifications** when downloads finish or fail (several at once are grouped into
  one). Click to open the folder. Can be turned off.
- **A plain desktop window** with a toolbar, a download list with progress bars, status
  filters (active, queued, paused, finished, failed) and a details panel. Closing it does not
  stop downloads.
- **Tray icon** with progress in its tooltip, and start / pause / quit in its menu.
  Minimising the window hides it in the tray; a click brings it back. Optionally starts at
  login, so queued downloads continue without opening anything.
- **Full command-line control.** `add`, `ls`, `info`, `pause`, `resume`, `rm`, `clean`,
  `config`, `watch` — with `--json` output for scripts.
- **Small and self-contained.** One ~20 MB binary for the window, the command line and the
  background service. Pure Rust TLS (rustls), no OpenSSL, no external tools.

## Installation

### Download

[Releases](https://github.com/johnykvsky/rget/releases) have a build for x86-64, made on Ubuntu
24.04: it needs glibc 2.39 or newer, and OpenGL for the window. To install it for the current user,
with `~/.local/bin` in your `PATH`:

```sh
tar -xzf rget-*-linux-x86_64.tar.gz -C ~/.local --strip-components=1
update-desktop-database ~/.local/share/applications
```

This installs the same files as `make install` below.

### From source

You need a Rust toolchain (1.95 or newer; install with [rustup](https://rustup.rs/)) and `make`.

```sh
git clone https://github.com/johnykvsky/rget.git
cd rget
make install                  # builds, then installs for you in ~/.local (no sudo)
```

This installs the program, a menu entry and icon (so rget appears among your applications),
shell completions for bash, zsh and fish, and an optional systemd user unit. For rget in a
terminal, `~/.local/bin` must be in your `PATH` (it is on most distributions; `make install`
tells you if not). zsh users: add `~/.local/share/zsh/site-functions` to `fpath` for completions.

`make uninstall` removes all of it, and the start-at-login entry. Your download list and
settings in `~/.local/share/rget` are kept, and so are your downloaded files.

To install for all users instead:

```sh
make build                              # as yourself
sudo make install PREFIX=/usr/local     # and later: sudo make uninstall PREFIX=/usr/local
```

## Usage

### The window

Run `rget` with no arguments (or `rget gui`). It talks to the same background service as the
command line, so both always show the same list.

- **Add:** the <kbd>+</kbd> button or <kbd>Ctrl</kbd>+<kbd>N</kbd> for one link (with folder, file name,
  connections, checksum, referer, cookies, headers). The list button or <kbd>Ctrl</kbd>+<kbd>B</kbd>
  to paste text with many links, filter them and tick the ones you want.
- **Paste anywhere:** <kbd>Ctrl</kbd>+<kbd>V</kbd> in the window adds the links in the clipboard.
  Dropping a text file on the window adds the links in it.
- **Select** with click, <kbd>Ctrl</kbd>+click, <kbd>Shift</kbd>+click, <kbd>Ctrl</kbd>+<kbd>A</kbd>, or
  <kbd>↑</kbd>/<kbd>↓</kbd> (with <kbd>Shift</kbd> to mark several); then start, pause or remove
  from the toolbar, the Download menu or the right-click menu.
  <kbd>Del</kbd> removes from the list and keeps the files (asks first if any is unfinished),
  <kbd>Shift</kbd>+<kbd>Del</kbd> removes and deletes the files (always asks).
- **Double-click** a finished download to open it, any other to open its folder.
- **Close** the window (<kbd>Ctrl</kbd>+<kbd>Q</kbd>) and downloads keep going in the background.
  <kbd>Esc</kbd> hides it in the tray (or minimises it, without a tray icon); in a dialog or
  menu, <kbd>Esc</kbd> closes that first.
  *File → Quit and stop all downloads* stops the background service too.
- **Settings** (gear button, <kbd>Ctrl</kbd>+<kbd>,</kbd>): folder, downloads at once, connections,
  retries, notifications, tray, start at login — the same as `rget config`. The theme (*Auto*
  follows your desktop, *Light*, *Dark*) is only for the window. <kbd>Enter</kbd> saves.
- **One window:** starting rget again brings the open window to the front.

### The tray icon

While the background service runs, rget shows an icon in the system tray (on desktops that
have one: KDE, Cinnamon, XFCE, MATE, LXQt; GNOME needs the *AppIndicator* extension).

- **Click** it to open the window. Its tooltip says what is happening:
  *2 downloading, 3.1 MiB/s, 45% · 4 queued*.
- **Menu:** Show rget, Start all, Pause all, Quit (stops all downloads and the service).
- **Minimise** the window and it goes to the tray (turn off in Settings). Closing it does the
  same: downloads continue, and the icon brings the window back as you left it.

### Start at login

`rget config autostart on` (or the checkbox in Settings) starts the background service when
you log in: the tray icon appears and unfinished downloads continue, without opening the
window. It adds `~/.config/autostart/rget.desktop`; `off` removes it.

If you prefer systemd: `systemctl --user enable --now rget` (installed by `make install`).

### The download queue

```sh
rget add https://example.com/ubuntu.iso            # into your Downloads folder
rget add URL1 URL2 URL3 -d ~/isos                  # several at once, into a folder
rget add https://example.com/big.iso -c 8 --checksum sha256=4a3b…e91f
rget add https://example.com/file.zip --paused     # add now, start later

rget add --clipboard                    # every link in the clipboard: shows them, asks which
rget add --clipboard --filter .iso -y   # only .iso links, no questions
rget add -i links.txt -d ~/isos         # every link in a text file (# lines are skipped)
some-script | rget add -i -             # links from standard input

rget ls                 # the list, with progress, speed and ETA (finished: average speed)
rget watch              # the same, refreshed every second (Ctrl-C to quit)
rget info 3             # everything about download #3

rget pause 3            # pause #3        (rget pause --all)
rget resume 3           # resume it       (also retries failed downloads)
rget rm 3               # remove from the list, keep the files
rget rm 3 --delete-files   # remove and delete the file / partial data
rget clean              # remove finished downloads from the list (files stay)
```

```
  ID  STATE      DONE                   SIZE        SPEED      ETA  NAME
   1  done     100.0%              100.0 MiB   18.7 MiB/s           100MB.bin
   2  running   42.0%     2.0 GiB / 4.7 GiB   24.3 MiB/s     1:52  ubuntu.iso
   3  queued                                                        backup.tar.gz
   4  failed                                                        old.bin  (HTTP 404)
```

Options for `rget add`: `-d DIR`, `-o NAME` (single URL), `-c N`, `--checksum`, `--referer`,
`--user-agent`, `--cookie`, `-H "Name: value"`, `--paused`, `--force` (add a URL that is
already in the list), `--clipboard`, `-i FILE|-`, `--filter TEXT`, `-y` (don't ask).

When links come from the clipboard or a file and you are at a terminal, rget lists them and
asks: press Enter for all, `n` for none, or pick some like `1-3,7`. `rget ls --json` and `rget info ID --json` print machine-readable output;
`rget ls -s running -s queued` filters by state.

### Settings

```sh
rget config                          # show all settings
rget config max-active 2             # downloads running at the same time (default 3)
rget config connections 8            # default connections per download (default 4)
rget config download-dir ~/Downloads # default folder (default: your XDG download folder)
rget config retries 20               # failed attempts in a row before giving up (default 10)
rget config notifications off        # desktop notifications (default on)
rget config tray off                 # tray icon (default on)
rget config autostart on             # start with your session (default off)
```

### The background service

The first `rget` command that needs it starts the background service (`rget daemon`) by
itself. It keeps running after the terminal closes, so downloads continue. `rget shutdown`
stops it; interrupted downloads continue automatically the next time it starts. Only one
runs per user, and only one for each download list.

If the service did not stop normally (it crashed, was killed, or the power went off), the
downloads that were running come back **paused** instead of starting by themselves. Nothing
is lost: `rget resume ID` (or Start in the window) continues each from where it was. Queued
downloads that had not started yet stay queued.

| What | Where |
|---|---|
| Download list and settings | `~/.local/share/rget/downloads.json` (readable JSON, private to you) |
| Service log | `~/.local/share/rget/daemon.log` |
| Control socket | `$XDG_RUNTIME_DIR/rget/rget.sock` (private to you) |
| Window size, layout and theme | `~/.local/share/rget/gui.ron` |

### One-off downloads without the queue

`rget get` downloads a single file in the foreground, like `wget`, without the background
service:

```sh
rget get https://example.com/ubuntu.iso -d ~/Downloads -c 8
```

Press **Ctrl-C** to pause; run the **same command** again to resume.

While a download is in progress you will see two extra files next to it:

| File | Purpose |
|---|---|
| `NAME.part` | the data downloaded so far |
| `NAME.part.rget` | resume information (URL, size, validators, segment progress) |

Both disappear when the download completes.

Options for `rget get`: `-d DIR` (default: current folder), `-o NAME`, `-c N` (default 4),
`--checksum`, `--referer`, `--user-agent`, `--cookie`, `-H`, `--retries N`.
Exit codes: `0` success, `1` error, `2` invalid arguments, `130` paused with Ctrl-C.

### Proxy

rget honours the standard environment variables `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and
`NO_PROXY`. SOCKS works too, e.g. `ALL_PROXY=socks5h://127.0.0.1:1080` (`socks5h` also looks up
names through the proxy). The background service uses the variables it was started with: after
changing them, run `rget shutdown`.

### Troubleshooting

Set `RGET_LOG=debug` to print what the engine is doing (connections, splits, retries):

```sh
RGET_LOG=debug rget get https://example.com/file.iso
```

For queued downloads, look at `~/.local/share/rget/daemon.log`, or run the service in a
terminal to watch it live: `rget shutdown; RGET_LOG=debug rget daemon`.

## How it works

```
            ┌──────── rget daemon (background service) ────────┐
            │  queue + download engine     downloads.json      │
            │  tray icon + notifications                       │
            └──────────────▲───────────────────────────────────┘
                           │ Unix socket, private to you
            ┌──────────────┴───────────────────────┐
            │ the window   rget add / ls / pause … │
            └──────────────────────────────────────┘

rget-core   engine, queue manager, list storage, socket protocol (library, no UI)
rget        the program: window, command line, background service
```

The download itself works like this:

1. A first request (`Range: bytes=0-`) learns the file's name, size, validators and whether
   the server supports byte ranges. Its body is not wasted: it becomes the first segment.
2. More connections each take a segment and request it with a closed range plus `If-Range`.
   Data is written in place into the preallocated (so a full disk shows at once) `.part` file with positional writes.
3. About once a second: `fdatasync` the data, then atomically replace the control file
   (write → fsync → rename). The control file therefore never claims bytes that are not on disk.
4. When all segments are complete: verify the size and checksum, apply the server's timestamp,
   atomically rename `.part` to the final name and remove the control file.

Reliability is tested against a local HTTP server that injects faults: dropped connections,
stalls, server errors, connection limits, servers that ignore ranges or change the file between
runs, unsafe filenames — plus repeated hard kills of the download task in the middle of a
multi-connection transfer.

## Development

```sh
make debug      # debug build
make test       # all tests (they need dbus-daemon)
make lint       # rustfmt check + clippy (warnings are errors)
make check      # lint + test
make run ARGS="get https://example.com/file.bin"
make clean      # remove build artifacts (cargo clean)
make distclean  # also remove stray *.part / *.part.rget files
```

## Roadmap

- [x] **M1** Single-connection engine, crash-safe resume, retries, checksum, `rget get`
- [x] **M2** Multiple connections with dynamic segment splitting
- [x] **M3** Background service, download list, queue; `rget add / ls / info / pause / resume / rm / clean / config / watch`
- [x] **M4** Batch add from clipboard and text files; desktop notifications
- [x] **M5** GUI (egui): menu bar, icon toolbar, download list, details, settings
- [x] **M6** Tray icon, minimise / close to tray, desktop entry, packaging

Out of scope by design: BitTorrent, FTP, video-site extraction, browser integration server,
categories, schedulers and speed limits.

## License

[MIT](LICENSE). rget is an independent project inspired by uGet; it contains no uGet code.

## Compared with uGet

rget 0.0.1 against uGet 2.2.3 (its default curl plugin), measured on the same Linux computer.
Downloads came from a local test server that can limit the speed of each connection and cut
connections on purpose.

| | rget | uGet |
|---|---|---|
| **Typical server** (10 MiB/s per connection, 256 MiB) | **6.7 s** | 26.4 s (default) / 13.9 s (4 connections) |
| **50 small files** in the queue | **3.9 s** | 15.9 s |
| **Flaky server** (connection cut every 16 MiB) | **1.8 s** | 104.9 s |
| **Killed mid-download** (`kill -9`), then restarted | **download kept**, comes back paused; Resume finishes it | **forgets the download**; must be added again |
| Raw speed over loopback (1 GiB) | 1.2 s | 1.7 s (both limited by the disk) |
| Memory, window open: RSS / private | 186 / 33 MiB | **89 / 21 MiB** |
| Memory, window closed (tray only): RSS / private | **12.6 / 4.2 MiB** | 89 / 21 MiB |
| Processes / threads, window closed | 1 / 17 | 4 / 16 |
| CPU while idle | ~0.04 s per minute | ~0.04 s per minute |
| Start to window shown | **0.10 s** | 0.21 s |
| Size | 21 MB, one file, 4 shared libraries | 1.3 MB + GTK 3, libcurl, GStreamer… (98 shared libraries) |

- **Speed:** rget is much faster where it matters in real use: servers that limit each
  connection, many files, and flaky connections. On a fast local link both are limited by the
  disk. aria2, for reference, is as fast as rget on both the typical and the flaky server.
  (The flaky-server time was re-measured after rget learned to reconnect at once: 256 MiB at
  40 MiB/s per connection, median of 3 runs, rget 1.75 s and aria2 1.73 s; before, rget waited
  2 s after each drop and took 9.0 s.)
- **Reliability:** rget lost about one second of transfer to a hard kill. uGet saves its list
  only every 3 minutes, so downloads added recently vanish after a crash or power cut.
- **Memory:** with the window open, rget uses about 12 MiB more private memory than uGet. Its
  RSS looks twice as big because the window maps the graphics driver's shared libraries
  (about 127 MiB of shared code). With the window closed, rget needs about a fifth of uGet's
  memory.
