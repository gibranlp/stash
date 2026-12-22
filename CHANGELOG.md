# Changelog

## 1.0.8 — 2026-12-21

- Adjust volume in 2-percentage-point steps with `+`, `=`, and `-`.
- Show a skippable startup screen with a block-letter STASH logo in the active SpectrumOS accent colors and an animated ASCII cassette.
- Spin cassette reels beside the audio player text in Player, Radio, and Podcasts. The reels freeze when playback is paused, and the cassette hides in narrow terminals.
- Release the terminal before the in-app updater prompts for an administrator password. The standalone installer requests administrator access once per install.

## 1.0.7 — 2026-12-19

- Manage saved sync profiles from Healer and enable sync on connect for Android phones with stable MTP addresses.
- Open sync directly from Browser or Library with Shift+S, and browse for source and destination folders.
- See the current file and progress while syncing. Hide the popup, reopen it with F8, or cancel the transfer.
- Reuse verified file matches across runs. On Linux, batch Android MTP metadata and offer optional quick matching by filename and size for existing phone copies.
- Press ? to see shortcuts for the current screen.
- Add saved one-way sync profiles for folders and music libraries, with previews and Linux MTP destinations.

## 1.0.6 — 2026-12-13

- Discover and mount Android phones from the copy and move picker on Linux.
- Upload files to Android phones through native GIO and show progress while each file finishes.
- Show transfer speed and estimated time remaining during file operations.
- Reduce repeated filesystem checks and reuse the transfer buffer during batch copies.

## 1.0.5 — 2026-12-12

- Use Shift+Space in the Browser to select the files directly inside the highlighted folder or the highlighted file’s folder.
- Browse from the filesystem root and create folders in the copy and move destination pickers.
- Convert audio files to MP3, WAV, FLAC, or M4A from the Browser using FFmpeg.
- Open a fullscreen player visualizer with Shift+V.
- See folder sizes and playlist counts. Preserve the selected duplicate track during background Library scans.

## 1.0.4 — 2026-12-07

- Browse for music folders directly from the Library.
- Review likely duplicate songs and hide individual tracks or remove their files from the Library.

- Refresh album artwork sizing when the terminal font changes.
- Add a five-band player equalizer with built-in and custom presets.
- Keep externally opened videos playing after Stash closes.

## 1.0.2 — 2026-11-26

- Fix strict Clippy failures in shared-player settings, queue updates, and service migration without changing playback behavior.
- Run strict Clippy checks before publishing release binaries.

## 1.0.1 — 2026-11-23

- Select playback queue songs with `Insert`, `Shift+Up/Down`, or `*`, then copy them with `c` using the destination browser.
- Fix `Home` / `End` in the playback queue and preserve manual selection during unchanged shared-player updates.
- Navigate the playback queue with `PageUp` / `PageDown`; use `Shift+PageUp` / `Shift+PageDown` to scroll plain lyrics.
- Play all music in a folder and its subfolders with `Enter`; use arrow keys to expand and collapse folders.
- Keep the displayed shuffle order synchronized with the shared player so playback follows the randomized list sequentially.
- Preserve each song’s original queue number when shuffled, with three-digit numbering.
- Stop playback and shut down the shared background player when quitting with `q` or Ctrl+C.

## 1.0.0 — 2026-11-18

- Add Podcasts with directory search, persistent RSS subscriptions, feed URLs, cached episode lists, episode sorting, and atomic downloads to `~/Podcasts` for offline playback.
- Download missing album covers from MusicBrainz/Cover Art Archive and embed artwork in supported writable audio files, preserving existing covers and caching downloads for offline use.
- Move Track Information to the left and the playback queue/visualizer to the center; show album art as a compact, centered vinyl record with smooth rotation and a matching background.
- Balance Spectrum and Mirror visualizers across both sides, with bass at the outer edges and treble meeting in the center.
- Reorder tabs to 1 Browser, 2 Player, 3 Radio, 4 Podcasts, 5 Library, 6 Healer. Show only the active tab's name and use compact icon shortcut hints.
- Standardize Player, Radio and Podcasts playback keys. Use `s` to stop, `f` for radio favorites/podcast subscriptions, `R` to refresh podcasts, and `o` to sort episodes. Stopping cancels pending podcast autoplay.
- Improve large-list rendering and sorting, batch queue insertion, cancellable background file searches, embedded-art lookup, and audio-worker idle usage and cleanup. Add regression tests and reproducible performance probes.

## 0.9.3 — 2026-11-10

- Install Linux updates to `/usr/bin/stash`, including updates from older installation locations.
- Recognize Ghostty's Kitty graphics support so image previews and album covers render as images instead of pixelated text blocks.

## 0.9.2 — 2026-11-04

- Open audio files directly from a file manager ("Open with Stash"), including `file://` URIs: Stash starts in the file's folder, queues it and plays the chosen track.
- Prefer synced lyrics: keep searching LRCLIB for a synced upload when the exact match is plain, add NetEase Cloud Music as a synced source and lyrics.ovh as a last-resort plain source, and look for synced lyrics online even when the file has plain local lyrics.
- Retry lyrics lookups after temporary failures (offline, timeouts, rate limits) with a growing delay, show a stale cached copy when services are unreachable, and re-check plain or missing lyrics after a week.
- Parse `[mm:ss:xx]` timestamps and strip enhanced-LRC per-word marks.
- Add a Mirror visualizer mode (`v`) and smooth the spectrum into one continuous, palette-colored shape with less flicker; the visualizer now fills the space below the queue.
- Shuffle the queue right away when playback starts with shuffle on.

## 0.9.1 — 2026-11-02

- Fix "permission denied" when updating a Stash installed in a system directory such as `/usr/bin`: the verified update is now installed with `sudo` (or `doas`), which asks for your password.
- The install script now installs to `/usr/bin` on Linux and `/usr/local/bin` on macOS (asking for your password) and removes an older copy in `~/.local/bin`.
- Automatically mount USB sticks and external drives through udisks2 when Stash starts or when they are plugged in (Linux). Set `"auto_mount": false` in `config.json` to disable.

## 0.9.0 — 2026-10-30

- Add an Internet Radio screen (`5`) with the HAK.FM station lineup streamed from SomaFM through the existing audio engine, so volume, the visualizer, MPRIS and Discord activity work as for local tracks.
- Show the song on air and the station's recently played tracks, refreshed every 30 seconds; media next/previous keys switch stations while radio plays.
- Star favorite stations (`f`), show only favorites (`F`), and search stations by name, genre or description (`/`). Favorites persist in `config.json` as `radio_favorites`.
- Pausing radio disconnects and resuming reconnects live; dropped streams no longer advance the playback queue.

- Offer updates in a popup instead of replacing the executable in the background. Pressing `Y` closes Stash, downloads and verifies the update, installs it and reopens Stash in the new version with the same arguments; a failed install keeps the current version and reopens it.
- Fix "access denied" when updating on Windows by moving the running executable aside before installing the new one.
- `auto_update: false` now disables the popup only; `U` still installs updates.

## 0.8.0 — 2026-10-25

- Automatically install newer stable GitHub releases in the background, with periodic checks, retryable errors, and update status on every screen. Add `auto_update: false` for manual confirmation.
- Select actual uploaded release assets, verify size and SHA-256, stream downloads to temporary files, and replace the executable atomically. Preserve the installed copy when verification fails and prevent duplicate updates before restart.

- Fall back to streaming FFmpeg decoding for unsupported audio, including WebM/Opus files named `.mp3`; preserve seeking and stop decoder processes when playback ends. Recognize `.opus` files as audio.

- Improve lyrics searches with cleaned titles, main-artist variants, artist/title filename parsing, and broader fallback queries.
- Reject unrelated artists and substring title matches; use plain lyrics when a matching edit has different timing.
- Cache successful online lyrics, inspect all embedded tag blocks, and cancel obsolete searches after skipping a track.
- Recover from exact-lookup errors, bound network requests, and respect lyrics-service rate limits.

- Make Discord/Vesktop “Listening to Stash” reconnect reliably, retaining the current song while the client is offline.
- Refresh song metadata and progress after seeking, and clear activity on pause, stop, or exit.
- Discover additional IPC sockets, including Vesktop Flatpak and temporary-directory sockets; skip stale endpoints.
- Validate Discord acknowledgements and handle IPC pings without blocking playback.

## 0.7.1 — 2026-10-08

- Keep Linux MPRIS metadata and artwork responsive during playback updates.
- Encode artwork file URLs correctly and discover embedded artwork across tag types.
- Refresh media metadata when duration changes, retain filename title fallbacks, and report metadata publishing failures.
- Follow timestamped lyrics automatically, accounting for wrapped lines, and highlight the current lyric across the full row.
- Remove the lyrics Tab mode; use PageUp and PageDown to scroll plain lyrics.
- Add regression coverage for artwork URLs, lyric scrolling, and MPRIS delivery through playerctl and Quickshell.

SpectrumOS integration: Quickshell 0.3.1 exposes the artist as a string. SpectrumOS must use `player.trackArtist` instead of calling `.join()` on `player.trackArtists`. This receiver fix was applied locally in SpectrumOS and is separate from this Stash release.
