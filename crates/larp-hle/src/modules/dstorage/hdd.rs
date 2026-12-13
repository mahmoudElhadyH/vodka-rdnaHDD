//! HDD-aware DirectStorage reads, adapted from Victory-Hydra's C-LOOK arbiter
//! and bounded 256 KiB read-ahead cache. This module is deliberately isolated:
//! SSDs and the stock read path remain unchanged unless explicitly enabled.
//!
//! Enable with LARP_DSTORAGE_HDD=1. The cache is bounded to 4 MiB (16 x 256 KiB),
//! allocated lazily, keyed by the lifetime-stable DirectStorage file object and
//! aligned to 4 KiB. Requests larger than 128 KiB bypass read-ahead.

use std::sync::{Condvar, Mutex, OnceLock};

const SLOTS: usize = 16;
const BLOCK: usize = 256 * 1024;
const MAX_REQUEST: usize = 128 * 1024;
const PREEMPT: usize = 512 * 1024;
const ALIGN: u64 = !4095;

/// Classifies the archive path into HDD scheduling bands: 0 background media,
/// 2 urgent world/collision data, 1 normal assets. Conservative by design.
pub(crate) fn classify_path(path: &str) -> u8 {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit(['\\\\', '/']).next().unwrap_or("");
    if ["audio.rpf", "movies.rpf", "speech.rpf", "radio.rpf"].contains(&file)
        || file.starts_with("sfx") || file.starts_with("cutscene") || file.starts_with("anim")
    {
        return 0;
    }
    if ["levels.rpf", "navmeshes.rpf", "data.rpf", "packs.rpf", "script.rpf", "common.rpf"].contains(&file)
        || lower.contains("collision") || lower.contains("bounds") || lower.contains("roads")
        || lower.contains("navmesh") || file.ends_with(".ybn") || file.ends_with(".ybd")
    {
        return 2;
    }
    1
}

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_DSTORAGE_HDD")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"));
        if on {
            tracing::info!("dstorage: HDD C-LOOK arbitration and 4 MiB bounded read-ahead enabled (LARP_DSTORAGE_HDD=1)");
        }
        on
    })
}

#[derive(Clone, Copy)]
struct Waiter {
    class: u8,
    file: u64,
    offset: u64,
    id: u64,
}

struct State {
    busy: bool,
    granted: Option<u64>,
    next: u64,
    active_file: u64,
    head: u64,
    waiters: Vec<Waiter>,
}

impl State {
    const fn new() -> Self {
        Self { busy: false, granted: None, next: 1, active_file: 0, head: 0, waiters: Vec::new() }
    }

    fn key(&self, w: &Waiter) -> (std::cmp::Reverse<u8>, u8, u64, u64, u64) {
        let same = self.active_file != 0 && w.file == self.active_file;
        let (sweep, file) = if same && w.offset >= self.head {
            (0, 0)
        } else if same {
            (1, 0)
        } else {
            (2, w.file)
        };
        (std::cmp::Reverse(w.class), sweep, file, w.offset, w.id)
    }
}

struct Arbiter { state: Mutex<State>, wake: Condvar }
impl Arbiter {
    const fn new() -> Self { Self { state: Mutex::new(State::new()), wake: Condvar::new() } }

    fn acquire(&self, class: u8, file: u64, offset: u64) -> Guard<'_> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.busy && s.granted.is_none() && s.waiters.is_empty() {
            s.busy = true;
            s.active_file = file;
            s.head = offset;
            return Guard(self);
        }
        let id = s.next;
        s.next = s.next.wrapping_add(1).max(1);
        s.waiters.push(Waiter { class, file, offset, id });
        while s.granted != Some(id) {
            s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.granted = None;
        s.active_file = file;
        s.head = offset;
        Guard(self)
    }

    fn release(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.waiters.is_empty() {
            s.busy = false;
            s.granted = None;
        } else {
            let i = (0..s.waiters.len()).min_by_key(|&i| s.key(&s.waiters[i])).unwrap_or(0);
            let w = s.waiters.swap_remove(i);
            s.granted = Some(w.id);
            self.wake.notify_all();
        }
    }
}
struct Guard<'a>(&'a Arbiter);
impl Drop for Guard<'_> { fn drop(&mut self) { self.0.release(); } }
static ARBITER: Arbiter = Arbiter::new();

/// Serializes one bounded disk chunk. Higher classes win; equal classes use
/// a C-LOOK sweep on the active file to reduce HDD head seeks.
pub(crate) fn acquire(class: u8, file: u64, offset: u64) -> impl Drop {
    ARBITER.acquire(class.min(3), file, offset)
}

// A slot's buffer is exclusively accessed under CACHE. Store owned boxed slices
// separately to avoid self-referential slot state.
struct CacheSlot {
    file: u64, base: u64, len: usize, eof: bool, used: u64, data: Option<Box<[u8]>>,
}
impl CacheSlot {
    const fn empty() -> Self { Self { file: 0, base: 0, len: 0, eof: false, used: 0, data: None } }
}
struct Cache { slots: [CacheSlot; SLOTS], tick: u64 }
impl Cache {
    const fn new() -> Self { Self { slots: [const { CacheSlot::empty() }; SLOTS], tick: 0 } }

    fn cached(&mut self, file: u64, offset: u64, out: &mut [u8]) -> Option<usize> {
        if out.is_empty() { return Some(0); }
        let end = offset.checked_add(out.len() as u64)?;
        for s in &mut self.slots {
            if s.file != file || (s.len == 0 && !s.eof) || offset < s.base { continue; }
            let slot_end = s.base.saturating_add(s.len as u64);
            self.tick = self.tick.wrapping_add(1);
            s.used = self.tick;
            if end <= slot_end {
                let rel = (offset - s.base) as usize;
                out.copy_from_slice(&s.data.as_ref()?[rel..rel + out.len()]);
                return Some(out.len());
            }
            if s.eof {
                if offset >= slot_end { return Some(0); }
                let rel = (offset - s.base) as usize;
                let n = (s.len - rel).min(out.len());
                out[..n].copy_from_slice(&s.data.as_ref()?[rel..rel + n]);
                return Some(n);
            }
        }
        None
    }

    fn read(&mut self, file: u64, offset: u64, out: &mut [u8],
        mut raw: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>) -> std::io::Result<usize> {
        if out.is_empty() { return Ok(0); }
        if file == 0 || out.len() > MAX_REQUEST || offset.checked_add(out.len() as u64).is_none() {
            return raw(out, offset);
        }
        if let Some(n) = self.cached(file, offset, out) { return Ok(n); }
        let base = offset & ALIGN;
        let rel = (offset - base) as usize;
        let index = self.slots.iter().position(|s| s.file == file && s.base == base)
            .or_else(|| self.slots.iter().position(|s| s.len == 0 && !s.eof))
            .unwrap_or_else(|| self.slots.iter().enumerate().min_by_key(|(_, s)| s.used).map_or(0, |(i, _)| i));
        let s = &mut self.slots[index];
        s.file = 0; s.len = 0; s.eof = false;
        let data = s.data.get_or_insert_with(|| vec![0; BLOCK].into_boxed_slice());
        let mut filled = 0;
        let mut eof = false;
        while filled < BLOCK {
            match raw(&mut data[filled..], base + filled as u64)? {
                0 => { eof = true; break; }
                n => filled += n,
            }
        }
        if filled == 0 { return Ok(0); }
        self.tick = self.tick.wrapping_add(1);
        s.file = file; s.base = base; s.len = filled; s.eof = eof; s.used = self.tick;
        let n = filled.saturating_sub(rel).min(out.len());
        out[..n].copy_from_slice(&data[rel..rel + n]);
        Ok(n)
    }
}
static CACHE: Mutex<Cache> = Mutex::new(Cache::new());

/// Read one request in <=512 KiB arbitrated chunks. Small reads use the
/// 256 KiB aligned read-ahead cache; all disk I/O is kept outside caller locks.
pub(crate) fn read_at(
    file_id: u64, class: u8, offset: u64, out: &mut [u8],
    mut raw: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
) -> std::io::Result<()> {
    let mut done = 0usize;
    while done < out.len() {
        let len = (out.len() - done).min(PREEMPT);
        let at = offset + done as u64;
        let _guard = acquire(class, file_id, at);
        let mut chunk_done = 0usize;
        while chunk_done < len {
            let ask = (len - chunk_done).min(MAX_REQUEST);
            let target = &mut out[done + chunk_done..done + chunk_done + ask];
            let n = CACHE.lock().unwrap_or_else(|e| e.into_inner())
                .read(file_id, at + chunk_done as u64, target, |buf, pos| raw(buf, pos))?;
            if n == 0 { return Err(std::io::ErrorKind::UnexpectedEof.into()); }
            chunk_done += n;
        }
        done += len;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_ahead_serves_adjacent_reads_from_memory() {
        let mut c = Cache::new();
        let mut disk_reads = 0;
        let mut first = [0u8; 1024];
        c.read(7, 0, &mut first, |buf, at| {
            disk_reads += 1;
            for (i, b) in buf.iter_mut().enumerate() { *b = (at as usize + i) as u8; }
            Ok(buf.len())
        }).unwrap();
        let before = disk_reads;
        let mut next = [0u8; 1024];
        c.read(7, 1024, &mut next, |_, _| { disk_reads += 1; Ok(0) }).unwrap();
        assert_eq!(disk_reads, before);
        assert_eq!(next[0], 0);
        assert_eq!(next[255], 255);
    }

    #[test]
    fn large_reads_bypass_read_ahead() {
        let mut c = Cache::new();
        let mut out = vec![0; MAX_REQUEST + 1];
        let mut calls = 0;
        let n = c.read(9, 0, &mut out, |buf, _| { calls += 1; Ok(buf.len()) }).unwrap();
        assert_eq!(n, out.len());
        assert_eq!(calls, 1);
    }

    #[test]
    fn c_look_prefers_forward_sweep_on_same_file() {
        let s = State { busy: true, granted: None, next: 1, active_file: 5, head: 100,
            waiters: vec![
                Waiter { class: 1, file: 5, offset: 40, id: 1 },
                Waiter { class: 1, file: 5, offset: 120, id: 2 },
            ] };
        let winner = (0..s.waiters.len()).min_by_key(|&i| s.key(&s.waiters[i])).unwrap();
        assert_eq!(s.waiters[winner].id, 2);
    }
}
