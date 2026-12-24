# Changelog

## 0.1.9 — 2026-12-24

### Navigation

- The mouse's Back and Forward buttons move through the pages you visited, on Wayland and X11. They
  work with the pointer anywhere in the window, also over tiles, songs and text fields.
- The Back button on album, playlist and artist pages follows the same history, which now also
  remembers switching between Home, Explore, Library and EQ & Audio.
- With Now Playing open, the mouse's Back button closes it first. The buttons do nothing while a
  dialog or the mini player is open.
- Signing in or out removes album, playlist and artist pages from the history.

### Explore, search and detail pages

- Explore, search results and album, playlist and artist pages fetch artwork only for what is on or
  near the screen, as Home and the liked songs already did. Nothing is fetched for Explore before you
  open it.
- When Explore or an open page is read again, only the rows and tiles that changed are redrawn.

## 0.1.8 — 2026-12-23

### Playback session

- Neiro reopens where you left it: the last song, paused at the same position, with its queue
  (shuffled order and radio songs included), the open panel and your place in the lyrics.
- Nothing is streamed until you press play or seek. A song that was within its last 3 seconds
  starts over.
- Files and URLs given on the command line replace the restored queue.

### Library and liked songs

- Playlists and liked songs appear at once from a saved copy, and only the rows that changed are
  updated when the new answer arrives.
- Both lists are read at the same time and shown as they come in, instead of after the last request.
- Home, the library and the playlist badges share one request when they need the same list.
- Long song lists fetch artwork only for the rows on or near the screen.

### Home

- Home opens with the rows from last time and refreshes in the background. Opening it again after an
  hour refreshes it without a spinner.
- Each source of the signed-in Home loads on its own, so a slow one no longer holds up the rest. If
  one fails, its saved rows stay.
- Only rows and tiles that changed are redrawn, and artwork is fetched as you scroll.

### Privacy

- The settings database (`neiro.redb`), which now holds these copies and the last queue, is readable
  only by you (mode `0600`).
- The saved lists and Home are deleted when you sign out, when a new account signs in and when
  access is revoked. Signing out or losing access also deletes the saved queue.

## 0.1.7 — 2026-12-22

### Playback

- HTTP reads now check the active seek epoch so a seek no longer cancels its own reads.
  Stalled reads time out after 5 seconds so the stream can retry.
- Playback buffers 100 ms of audio on start and after seeking. If the buffer runs dry, audio
  fades out and playback waits for 200 ms of audio before fading back in.
- Switching output devices preserves the playback position. A temporary glitch or a change
  of the system default no longer reopens the output or clears the selected device.
- If the next song stalls during a crossfade, the current song keeps playing at full volume.
  The fade advances only while both songs have audio.
- Each buffer flush now signals the audio callback through `flush_epoch` so it can reset DSP
  state. Changes to preamp gain, filters and bypass are smoother.
- Damaged packets with a known duration are replaced with silence and short fades.
- The mixer reuses audio chunks, and a separate thread handles diagnostic I/O.

### PipeWire

- The audio thread requests real-time priority through `cpal`'s `realtime-dbus` feature.
  Packages recommend `rtkit`. Building from source now requires the D-Bus development files.
- Neiro asks PipeWire for a buffer of 2048 frames (43 ms at 48 kHz).

### Interface

- Scrolling over the equalizer's preamp and band sliders no longer changes their values.
- Refreshed all five screenshots and updated the AppStream metadata.

## 0.1.6

### Autoplay radio

- When a queue reaches its last two songs, Neiro goes on with a radio. This now covers playlists,
  albums and lists too, not only single songs.
- Songs the radio added sit under an **Autoplay** header in Up next, and **Clear radio queue** takes
  the upcoming ones out again.
- A switch in Up next and under **EQ & Audio** turns autoplay off.
- The radio skips what is already queued and the last 50 songs played, and takes a song's album audio
  rather than its music video when YouTube offers both.

### Equalizer and DSP

- The ten bands are now fully parametric: peaking, low shelf or high shelf, with their own frequency
  and Q. The graph shows the combined response.
- New effects, all off by default: a soft-knee compressor, tube warmth and an algorithmic reverb.
- The switch at the top now bypasses all sound processing.
- Presets are shared with [Kōon DSP](https://github.com/egehansimarikk/koondsp) through
  `~/.config/koondsp/profiles/`: load, save, save as and delete them from either app. Changes made
  elsewhere show up within seconds.
- AutoEQ imports become shared presets, and their bands can now be edited. Files may hold up to 32
  filters.
- Profiles imported with earlier versions are moved to the shared folder on the first start.

If Kōon DSP processes all system sound while Neiro applies the same preset, the correction is applied
twice. Use it in one of the two.

## 0.1.5

### Offline playback

- Songs are cached on disk, encrypted, and replay without downloading. The least recently played go
  first when the cache is full (2 GiB by default, 512 MiB to 10 GiB).
- **Keep offline** for songs, playlists, albums and liked songs; kept tracks are never evicted.
- The next songs in the queue are downloaded before they play.
- Cached and kept songs are listed under Library → Offline, also when signed out.
