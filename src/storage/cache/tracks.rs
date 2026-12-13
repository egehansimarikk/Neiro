//! What is known about each cached or kept track, in the cache index: enough to list and play it
//! without the network, how often it was played, and whether it is kept offline.

use std::collections::HashSet;

use redb::{ReadableDatabase as _, ReadableTable as _, TableDefinition};
use serde::{Deserialize, Serialize};

use super::{Cache, ENTRIES, Kind, id, now_ms};
use crate::{shutdown, storage::Error};

/// Video id → [`TrackRecord`] as JSON.
const TRACKS: TableDefinition<&str, &[u8]> = TableDefinition::new("tracks");

/// What a list needs to show a track, and to ask for it again.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackMeta {
    pub title: String,
    pub artists: String,
    pub album: String,
    pub artist_id: Option<String>,
    pub album_id: Option<String>,
    pub duration_secs: Option<u32>,
    pub thumbnail: Option<String>,
    pub explicit: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackRecord {
    pub video_id: String,
    pub meta: TrackMeta,
    /// The key of its audio in the cache; empty before there is any.
    pub audio_key: String,
    pub size: u64,
    pub bitrate_kbps: Option<u32>,
    /// Milliseconds since the epoch, 0 if never.
    pub last_played: u64,
    pub play_count: u32,
    /// Kept offline by itself.
    pub pinned: bool,
    /// The kept playlists and albums it belongs to.
    pub lists: Vec<String>,
    /// Whether the audio is on disk now (not stored).
    #[serde(skip)]
    pub cached: bool,
}

impl TrackRecord {
    /// Kept offline, by itself or with a list.
    pub fn kept(&self) -> bool {
        self.pinned || !self.lists.is_empty()
    }

    fn entry_id(&self) -> Option<String> {
        (!self.audio_key.is_empty()).then(|| id(Kind::Audio, &self.audio_key))
    }
}

type Table<'a> = redb::Table<'a, &'static str, &'static [u8]>;

fn get(
    table: &impl redb::ReadableTable<&'static str, &'static [u8]>,
    video_id: &str,
) -> Result<Option<TrackRecord>, Error> {
    Ok(table
        .get(video_id)?
        .and_then(|bytes| serde_json::from_slice(bytes.value()).ok()))
}

fn put(table: &mut Table<'_>, record: &TrackRecord) -> Result<(), Error> {
    let bytes = serde_json::to_vec(record)?;
    table.insert(record.video_id.as_str(), bytes.as_slice())?;
    Ok(())
}

fn all(
    table: &impl redb::ReadableTable<&'static str, &'static [u8]>,
) -> Result<Vec<TrackRecord>, Error> {
    let mut records = Vec::new();
    for entry in table.iter()? {
        let (_, value) = entry?;
        records.extend(serde_json::from_slice::<TrackRecord>(value.value()).ok());
    }
    Ok(records)
}

impl Cache {
    /// Protect what is kept, and forget records that nothing stands behind any more.
    pub(super) fn load_tracks(&self, entries: &HashSet<String>) -> Result<(), Error> {
        let mut state = self.state();
        let write = self.inner.db.begin_write()?;
        {
            let mut table = write.open_table(TRACKS)?;
            for record in all(&table)? {
                let audio = record.entry_id().filter(|id| entries.contains(id));
                if record.kept() {
                    state.protected.extend(audio);
                } else if audio.is_none() {
                    table.remove(record.video_id.as_str())?;
                }
            }
        }
        write.commit()?;
        Ok(())
    }

    /// Drop the records of tracks that are neither kept nor on disk.
    pub(super) fn prune_tracks(&self) -> Result<(), Error> {
        let gone: Vec<String> = self
            .tracks()?
            .into_iter()
            .filter(|r| !r.kept() && !r.cached)
            .map(|r| r.video_id)
            .collect();
        let _state = self.state();
        let write = self.inner.db.begin_write()?;
        {
            let mut table = write.open_table(TRACKS)?;
            for video_id in gone {
                table.remove(video_id.as_str())?;
            }
        }
        write.commit()?;
        Ok(())
    }

    /// Every track with a record.
    pub fn tracks(&self) -> Result<Vec<TrackRecord>, Error> {
        let read = self.inner.db.begin_read()?;
        let entries = read.open_table(ENTRIES)?;
        let mut records = all(&read.open_table(TRACKS)?)?;
        for record in &mut records {
            record.cached = match record.entry_id() {
                Some(id) => entries.get(id.as_str())?.is_some(),
                None => false,
            };
        }
        Ok(records)
    }

    /// Change the records of `tracks` (made if new), or with `None` every record, and protect or
    /// release their audio to match.
    fn change(
        &self,
        tracks: Option<&[(&str, &TrackMeta)]>,
        change: impl Fn(&mut TrackRecord),
    ) -> Result<(), Error> {
        let mut state = self.state();
        let write = self.inner.db.begin_write()?;
        let mut changed = Vec::new();
        {
            let mut table = write.open_table(TRACKS)?;
            let records = match tracks {
                Some(tracks) => {
                    let mut records = Vec::with_capacity(tracks.len());
                    for &(video_id, meta) in tracks {
                        let mut record = get(&table, video_id)?.unwrap_or_else(|| TrackRecord {
                            video_id: video_id.to_owned(),
                            ..TrackRecord::default()
                        });
                        if !meta.title.is_empty() {
                            record.meta = meta.clone();
                        }
                        records.push(record);
                    }
                    records
                }
                None => all(&table)?,
            };
            for mut record in records {
                let before = record.entry_id();
                change(&mut record);
                put(&mut table, &record)?;
                changed.push((before, record));
            }
        }
        write.commit()?;
        for (before, record) in changed {
            // A copy that was replaced by another is an ordinary entry again.
            if let Some(before) = before {
                state.protected.remove(&before);
            }
            if let Some(id) = record.entry_id() {
                if record.kept() {
                    state.protected.insert(id);
                } else {
                    state.protected.remove(&id);
                }
            }
        }
        Ok(())
    }

    /// Store a track's audio (already sealed) under `audio_key`, with what is known about it.
    pub fn store_track(
        &self,
        video_id: &str,
        meta: &TrackMeta,
        audio_key: &str,
        sealed: &[u8],
        plain_size: u64,
    ) -> Result<(), Error> {
        if shutdown::closing() {
            return Ok(());
        }
        // The record comes first: a kept track must be protected when its audio arrives.
        self.change(Some(&[(video_id, meta)]), |record| {
            audio_key.clone_into(&mut record.audio_key);
            record.size = plain_size;
            record.bitrate_kbps = record
                .meta
                .duration_secs
                .filter(|&secs| secs > 0)
                .map(|secs| (plain_size * 8 / u64::from(secs) / 1000) as u32);
        })?;
        self.write(Kind::Audio, audio_key, sealed)
    }

    /// Keep tracks offline, by themselves (`list` is `None`) or as a playlist or album.
    pub fn pin(&self, tracks: &[(&str, &TrackMeta)], list: Option<&str>) -> Result<(), Error> {
        self.change(Some(tracks), |record| match list {
            None => record.pinned = true,
            Some(list) => {
                if !record.lists.iter().any(|l| l == list) {
                    record.lists.push(list.to_owned());
                }
            }
        })
    }

    /// Stop keeping a track, however it was kept. Its audio stays until evicted.
    pub fn unpin(&self, video_id: &str) -> Result<(), Error> {
        self.change(Some(&[(video_id, &TrackMeta::default())]), |record| {
            record.pinned = false;
            record.lists.clear();
        })
    }

    /// Stop keeping a list; a track kept otherwise stays kept.
    pub fn unpin_list(&self, list: &str) -> Result<(), Error> {
        self.change(None, |record| record.lists.retain(|l| l != list))
    }

    /// The track started playing.
    pub fn played(&self, video_id: &str, meta: &TrackMeta) -> Result<(), Error> {
        self.change(Some(&[(video_id, meta)]), |record| {
            record.play_count = record.play_count.saturating_add(1);
            record.last_played = now_ms();
        })
    }

    /// Forget every track and all audio, the kept ones too (sign-out).
    pub fn forget_tracks(&self) -> Result<(), Error> {
        let keys: Vec<String> = self
            .tracks()?
            .into_iter()
            .map(|r| r.audio_key)
            .filter(|k| !k.is_empty())
            .collect();
        {
            let mut state = self.state();
            state.protected.clear();
            let write = self.inner.db.begin_write()?;
            write.delete_table(TRACKS)?;
            write.open_table(TRACKS)?;
            write.commit()?;
        }
        for key in keys {
            self.remove(Kind::Audio, &key);
        }
        // Audio stored before there were records.
        let stray: Vec<String> = {
            let read = self.inner.db.begin_read()?;
            let table = read.open_table(ENTRIES)?;
            let mut stray = Vec::new();
            for entry in table.iter()? {
                let (key, _) = entry?;
                if key.value().starts_with(Kind::Audio.dir()) {
                    stray.push(key.value().to_owned());
                }
            }
            stray
        };
        self.remove_ids(Kind::Audio, &stray)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::storage::test_dir;

    fn meta(title: &str) -> TrackMeta {
        TrackMeta {
            title: title.into(),
            duration_secs: Some(10),
            ..TrackMeta::default()
        }
    }

    fn tiny(_: Kind) -> u64 {
        100
    }

    fn store(cache: &Cache, video_id: &str, bytes: usize) {
        std::thread::sleep(std::time::Duration::from_millis(3));
        cache
            .store_track(video_id, &meta(video_id), video_id, &vec![1; bytes], 40_000)
            .unwrap();
    }

    fn record(cache: &Cache, video_id: &str) -> Option<TrackRecord> {
        cache
            .tracks()
            .unwrap()
            .into_iter()
            .find(|r| r.video_id == video_id)
    }

    #[test]
    fn kept_tracks_outlive_eviction_clearing_and_reopening() {
        let dir = test_dir("tracks");
        let index = dir.join("cache.redb");
        let cache = Cache::open_with(&index, &dir, tiny).unwrap();
        store(&cache, "a", 40);
        cache.pin(&[("a", &meta("a"))], None).unwrap();
        store(&cache, "b", 40);
        store(&cache, "c", 40);
        // "a" is older than "b", but kept.
        assert!(cache.contains(Kind::Audio, "a"));
        assert!(!cache.contains(Kind::Audio, "b"));
        assert!(cache.contains(Kind::Audio, "c"));
        assert_eq!(record(&cache, "a").unwrap().bitrate_kbps, Some(32));

        cache.played("a", &meta("a")).unwrap();
        cache.played("a", &meta("a")).unwrap();
        cache.write(Kind::Covers, "art", &[0; 10]).unwrap();
        cache.clear().unwrap();
        assert!(cache.contains(Kind::Audio, "a"));
        assert!(!cache.contains(Kind::Audio, "c"));
        assert!(!cache.contains(Kind::Covers, "art"));
        assert_eq!(cache.usage(), 40);
        assert!(record(&cache, "c").is_none());
        drop(cache);

        let cache = Cache::open_with(&index, &dir, tiny).unwrap();
        let a = record(&cache, "a").unwrap();
        assert!(a.cached && a.pinned);
        assert_eq!(a.play_count, 2);
        // No room beside the kept one: the newcomer is the one that goes.
        store(&cache, "d", 70);
        assert!(!cache.contains(Kind::Audio, "d"));
        assert!(cache.contains(Kind::Audio, "a"));

        // Released, it is evicted like any other.
        cache.unpin("a").unwrap();
        store(&cache, "e", 70);
        assert!(!cache.contains(Kind::Audio, "a"));
        drop(cache);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_replaced_copy_of_a_kept_track_is_no_longer_protected() {
        let dir = test_dir("tracks-replaced");
        let cache = Cache::open_with(&dir.join("cache.redb"), &dir, tiny).unwrap();
        cache.pin(&[("a", &meta("a"))], None).unwrap();
        store(&cache, "a", 40);
        cache
            .store_track("a", &meta("a"), "account:a", &[1; 40], 40_000)
            .unwrap();
        store(&cache, "b", 40);
        assert!(!cache.contains(Kind::Audio, "a"));
        assert!(cache.contains(Kind::Audio, "account:a"));
        drop(cache);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_track_is_kept_while_any_list_or_pin_holds_it() {
        let dir = test_dir("tracks-lists");
        let cache = Cache::open_with(&dir.join("cache.redb"), &dir, tiny).unwrap();
        // Pinned before there is any audio.
        cache.pin(&[("a", &meta("a"))], Some("PLx")).unwrap();
        cache.pin(&[("a", &meta("a"))], Some("PLy")).unwrap();
        cache.pin(&[("a", &meta("a"))], Some("PLy")).unwrap();
        assert!(!record(&cache, "a").unwrap().cached);
        store(&cache, "a", 90);
        cache.unpin_list("PLx").unwrap();
        assert_eq!(record(&cache, "a").unwrap().lists, ["PLy"]);
        store(&cache, "b", 60);
        assert!(cache.contains(Kind::Audio, "a"));
        cache.unpin_list("PLy").unwrap();
        assert!(!record(&cache, "a").unwrap().kept());

        // A lower limit is enforced on request.
        cache.set_audio_limit(10);
        cache.trim().unwrap();
        assert_eq!(cache.usage(), 0);

        cache.set_audio_limit(0);
        cache.pin(&[("c", &meta("c"))], None).unwrap();
        store(&cache, "c", 40);
        cache.forget_tracks().unwrap();
        assert!(cache.tracks().unwrap().is_empty());
        assert_eq!(cache.usage(), 0);
        assert_eq!(fs::read_dir(dir.join("audio")).unwrap().count(), 0);
        drop(cache);
        fs::remove_dir_all(&dir).unwrap();
    }
}
