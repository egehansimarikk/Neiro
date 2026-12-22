# Changelog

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
