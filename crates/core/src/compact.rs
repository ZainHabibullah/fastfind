//! Merges a snapshot's delta into a new base index (SPEC.md §5, compaction).
//!
//! O(n) and allocation-free per entry: entries are copied in id order, the
//! name order is a merge of the base order with the (few) changed entries,
//! and the record map is remapped rather than rebuilt from file ids.

use rayon::prelude::*;

use crate::error::CoreError;
use crate::index::{flags, Entry, Link, VolumeIndex, NONE, ROOT};
use crate::snapshot::Snapshot;

/// Largest record number accepted from the delta (same bound as the builder).
const MAX_RECORD: usize = 1 << 34;

/// Builds a new base equal to `snap` (base + delta), with entry ids
/// renumbered densely. `meta.next_usn` is set to the snapshot's position.
pub fn compact(snap: &Snapshot) -> Result<VolumeIndex, CoreError> {
    let base = &**snap.base();
    let delta = &**snap.delta();
    let base_len = base.len() as u32;
    let bound = delta.id_bound() as usize;

    // Old id -> new id. Kept base entries first (in base order), then new
    // entries in id order.
    let mut new_id = vec![NONE; bound];
    let mut next = 0u32;
    for i in 0..base_len {
        if snap.contains(i) {
            new_id[i as usize] = next;
            next += 1;
        }
    }
    let mut added: Vec<u32> = delta
        .live()
        .map(|it| it.id)
        .filter(|&g| g >= base_len)
        .collect();
    added.sort_unstable();
    for &g in &added {
        new_id[g as usize] = next;
        next += 1;
    }
    let n = next as usize;

    let name_cap = base.names.len() + delta.heap_bytes() / 2;
    let mut entries: Vec<Entry> = Vec::with_capacity(n);
    let mut names: Vec<u8> = Vec::with_capacity(name_cap);
    let mut folded: Vec<u8> = Vec::with_capacity(name_cap);
    let mut seq: Vec<u16> = Vec::with_capacity(n);
    let ids = (0..base_len)
        .filter(|&i| new_id[i as usize] != NONE)
        .chain(added.iter().copied());
    for g in ids {
        let name = snap.name(g);
        let name_off = u32::try_from(names.len())
            .map_err(|_| CoreError::TooLarge("name arena exceeds 4 GiB"))?;
        let name_len = u16::try_from(name.len())
            .map_err(|_| CoreError::TooLarge("single name longer than 65535 bytes"))?;
        names.extend_from_slice(name);
        names.push(0);
        folded.extend_from_slice(snap.folded_name(g));
        folded.push(0);
        let old_parent = snap.parent(g);
        let parent = if old_parent == NONE {
            NONE
        } else {
            new_id.get(old_parent as usize).copied().unwrap_or(NONE)
        };
        let mut fl = snap.flags(g) & !flags::ORPHAN;
        if g != ROOT && parent == NONE {
            fl |= flags::ORPHAN;
        }
        entries.push(Entry {
            name_off,
            parent,
            name_len,
            flags: fl,
            _pad: 0,
        });
        seq.push(delta.seq_of(base, g));
    }
    // Changes are applied one by one, so a hostile or inconsistent stream
    // could leave a loop of parents: detach it rather than save it.
    crate::index::break_parent_cycles(&mut entries);

    // Name order: merge the base order (minus changed entries) with the
    // changed and new entries, which the snapshot slots between base ranks.
    let mut changed: Vec<(u64, u32)> = delta
        .live()
        .map(|it| (snap.name_key(it.id), it.id))
        .collect();
    changed.sort_unstable();
    let mut name_rank = vec![0u32; n];
    let mut pos = 0u32;
    let mut k = 0usize;
    let mut place = |g: u32, pos: &mut u32| {
        if let Some(&ni) = new_id.get(g as usize) {
            if let Some(slot) = name_rank.get_mut(ni as usize) {
                *slot = *pos;
                *pos += 1;
            }
        }
    };
    for (r, &b) in base.name_order().iter().enumerate() {
        let bkey = (r as u64 + 1) << 32;
        while k < changed.len() && changed[k].0 < bkey {
            place(changed[k].1, &mut pos);
            k += 1;
        }
        if !delta.is_stale(b) {
            place(b, &mut pos);
        }
    }
    for &(_, g) in &changed[k..] {
        place(g, &mut pos);
    }
    if pos as usize != n {
        return Err(CoreError::Format(format!(
            "compaction ranked {pos} of {n} entries"
        )));
    }

    // Record map: remap the base map, then apply the delta's records.
    let mut rec_to_idx: Vec<u32> = base
        .rec_to_idx
        .par_iter()
        .map(|&g| {
            if g == NONE {
                NONE
            } else {
                new_id.get(g as usize).copied().unwrap_or(NONE)
            }
        })
        .collect();
    for (&rec, &g) in delta.recs() {
        let Ok(r) = usize::try_from(rec) else {
            continue;
        };
        if r > MAX_RECORD {
            continue;
        }
        if r >= rec_to_idx.len() {
            rec_to_idx.resize(r + 1, NONE);
        }
        rec_to_idx[r] = if g == NONE {
            NONE
        } else {
            new_id.get(g as usize).copied().unwrap_or(NONE)
        };
    }

    // Hard links: the base's, minus records whose links changed, plus the
    // delta's current lists.
    let remap = |rec: u64, g: u32| {
        let idx = new_id.get(g as usize).copied().unwrap_or(NONE);
        (idx != NONE).then_some(Link { rec, idx, _pad: 0 })
    };
    let mut links: Vec<Link> = base
        .links
        .iter()
        .filter(|l| !delta.links().contains_key(&l.rec))
        .filter_map(|l| remap(l.rec, l.idx))
        .collect();
    for (&rec, list) in delta.links() {
        links.extend(list.iter().filter_map(|&g| remap(rec, g)));
    }
    links.sort_unstable_by_key(|l| (l.rec, l.idx));

    let mut meta = base.meta().clone();
    meta.next_usn = snap.position();
    Ok(VolumeIndex {
        entries,
        names,
        folded,
        seq,
        rec_to_idx,
        name_rank,
        links,
        meta,
        dir_paths: std::sync::OnceLock::new(),
        name_order: std::sync::OnceLock::new(),
    })
}
