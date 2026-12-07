//! Checkpoints: the latest journal positions and the changes since the build, saved now and
//! then (and when quitting) so a restart resumes instead of rebuilding.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Instant;

use super::{CHECKPOINT_MAGIC, CHECKPOINTS, Shared};
use crate::index::Overlay;
use crate::journal::Cursor;

struct CountingWriter<W> {
    inner: W,
    written: u64,
}

impl<W: io::Write> io::Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A little-endian `u32` from the front of `r`, which then starts after it.
fn take_u32(r: &mut &[u8]) -> Option<usize> {
    let (head, rest) = r.split_at_checked(4)?;
    *r = rest;
    Some(u32::from_le_bytes(head.try_into().ok()?) as usize)
}

impl Shared {
    /// Saves a checkpoint: the latest journal position per root plus changes recorded since the
    /// build. After a reboot the journal has usually overwritten the build-time position; with this
    /// we resume from the latest one instead of rebuilding. Roots without the journal are watched,
    /// and what the watcher saw can't be seen again after a restart: saved here too, it is found
    /// after one (until then a fresh saved index was loaded without it). Skipped while changes are
    /// pending or a rebuild runs. `now`: whenever anything changed since the last one, not when
    /// [`CHECKPOINTS`] says (quitting).
    pub(super) fn save_checkpoint(&self, now: bool) {
        let Some(cache) = &self.opts.cache else {
            return;
        };
        // One at a time: the periodic one and the one at quit write the same files.
        let _saving = self.saving.lock();
        let watched = !self.opts.passive && self.has_unjournaled();
        // Take positions before checking the queue: anything arriving later has a newer position
        // and is replayed on restart, never lost.
        let cursors = self.latest.lock().clone();
        if !watched && cursors.iter().all(Option::is_none) {
            return;
        }
        let moved = cursors != *self.checkpointed.lock();
        let last = *self.last_checkpoint.lock();
        let changes = self
            .overlay
            .lock()
            .seq()
            .saturating_sub(last.map_or(0, |(_, seq)| seq));
        let due = if now {
            changes > 0 || moved
        } else {
            CHECKPOINTS.due(changes, moved, last.map(|(at, _)| at.elapsed()))
        };
        if !due {
            return;
        }
        if !self.pending.lock().is_empty()
            || self.draining.load(Ordering::Acquire)
            || self.building.load(Ordering::Acquire)
        {
            return;
        }
        let Some(index) = self.index.read().clone() else {
            return;
        };
        let path = checkpoint_path(cache);
        // Not flushed to disk (`fs::replace_file`): checkpoints are frequent, and one cut short by a
        // power loss fails its magic check on load and is rebuilt. Stream straight through a
        // buffered file writer instead of buffering the whole checkpoint in memory.
        let tmp = path.with_extension("checkpoint.tmp");
        let write_result = (|| -> io::Result<(u64, u64)> {
            let file = std::fs::File::create(&tmp)?;
            let mut w = CountingWriter {
                inner: io::BufWriter::with_capacity(64 * 1024, file),
                written: 0,
            };
            w.write_all(CHECKPOINT_MAGIC)?;
            w.write_all(&crate::index::unix_secs(index.built_at()).to_le_bytes())?;
            // One per root, `None` for one without the journal (and for every one before it follows).
            let roots = self.opts.roots.len();
            w.write_all(&(roots as u32).to_le_bytes())?;
            for cursor in (0..roots).map(|i| cursors.get(i).copied().flatten()) {
                match cursor {
                    Some(c) => {
                        w.write_all(&[1])?;
                        w.write_all(&c.journal.to_le_bytes())?;
                        w.write_all(&c.usn.to_le_bytes())?;
                    }
                    None => w.write_all(&[0; 17])?,
                }
            }
            let seq = {
                let overlay = self.overlay.lock();
                overlay.write_to(&mut w)?;
                overlay.seq()
            };
            // The skipped folders changed since the index counted them: the journal isn't replayed
            // from before this position again.
            {
                let skipped = self.skipped.lock();
                w.write_all(&(skipped.changed.len() as u32).to_le_bytes())?;
                for key in skipped.changed.keys() {
                    w.write_all(&(key.len() as u32).to_le_bytes())?;
                    w.write_all(key.as_bytes())?;
                }
            }
            w.flush()?;
            let written = w.written;
            drop(w);
            std::fs::rename(&tmp, &path)?;
            Ok((seq, written))
        })();
        match write_result {
            Ok((seq, written)) => {
                *self.checkpointed.lock() = cursors;
                *self.last_checkpoint.lock() = Some((Instant::now(), seq));
                self.checkpoint_writes.fetch_add(1, Ordering::Relaxed);
                self.checkpoint_bytes.fetch_add(written, Ordering::Relaxed);
            }
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                log::warn!("failed to save index checkpoint {}: {err}", path.display());
            }
        }
    }

    /// Loads the checkpoint (after the saved index): if it belongs to the same index, puts its
    /// changes back in the overlay and records the latest positions for `choose_sources`.
    pub(super) fn load_checkpoint(&self) {
        let Some(cache) = &self.opts.cache else {
            return;
        };
        let Ok(bytes) = std::fs::read(checkpoint_path(cache)) else {
            return;
        };
        let Some(index) = self.index.read().clone() else {
            return;
        };
        let parsed = (|| -> Option<(Vec<Option<Cursor>>, Overlay, Vec<String>)> {
            let mut r = bytes.as_slice();
            let mut take = |n: usize| -> Option<&[u8]> {
                let (head, rest) = r.split_at_checked(n)?;
                r = rest;
                Some(head)
            };
            if take(8)? != CHECKPOINT_MAGIC {
                return None;
            }
            let built = u64::from_le_bytes(take(8)?.try_into().ok()?);
            if built != crate::index::unix_secs(index.built_at()) {
                return None;
            }
            let count = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
            if count != self.opts.roots.len() {
                return None;
            }
            let mut cursors = Vec::with_capacity(count);
            for _ in 0..count {
                let c = take(17)?;
                cursors.push((c[0] == 1).then(|| Cursor {
                    journal: u64::from_le_bytes(c[1..9].try_into().unwrap_or_default()),
                    usn: i64::from_le_bytes(c[9..17].try_into().unwrap_or_default()),
                }));
            }
            let overlay = Overlay::read_from(&mut r).ok()?;
            let changed = take_u32(&mut r)?;
            let mut skipped = Vec::new();
            for _ in 0..changed {
                let len = take_u32(&mut r)?;
                let (key, rest) = r.split_at_checked(len)?;
                skipped.push(String::from_utf8(key.to_vec()).ok()?);
                r = rest;
            }
            Some((cursors, overlay, skipped))
        })();
        match parsed {
            Some((cursors, overlay, skipped)) => {
                log::info!("resuming index from checkpoint ({} changes)", overlay.len());
                *self.overlay.lock() = overlay;
                let mut changes = self.skipped.lock();
                for key in skipped {
                    changes.seq += 1;
                    let seq = changes.seq;
                    changes.changed.insert(key, seq);
                }
                drop(changes);
                self.checkpointed.lock().clone_from(&cursors);
                *self.resumed_from.lock() = cursors;
            }
            None => log::info!("global search: checkpoint doesn't match index, ignored"),
        }
    }
}

/// Journal checkpoint file name (`index.bin` -> `index.checkpoint`). Shared by both saved
/// files; it records which index it belongs to.
fn checkpoint_path(cache: &Path) -> PathBuf {
    cache.with_extension("checkpoint")
}
