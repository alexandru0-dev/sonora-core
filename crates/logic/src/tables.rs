//! How the rows of a list are ordered, filtered and searched. A row is its index in the list, so an
//! order costs no copy of what it orders.

use std::cmp::Reverse;

use music::{Arrival, Track};

use crate::text::holds;

/// How far past either end of a range filter a value may lie and still be kept, since a slider
/// lands between whole numbers.
const ROOM: f32 = 0.5;

/// Sorts `rows` by the key each one maps to, reading every key once. Rows whose keys tie keep
/// the order they came in, in either direction.
pub fn ranked<K: Ord>(rows: &mut [usize], descending: bool, key: impl Fn(usize) -> K) {
    match descending {
        false => rows.sort_by_cached_key(|&row| key(row)),
        true => rows.sort_by_cached_key(|&row| Reverse(key(row))),
    }
}

/// Orders the rows of a list that comes in the order it was added, oldest first, so a
/// descending sort puts the latest addition on top whichever end the provider lists it at.
pub fn by_arrival(arrival: Arrival, descending: bool, rows: &mut [usize]) {
    rows.sort_unstable();
    let newest_first = matches!(arrival, Arrival::NewestFirst);
    if newest_first != descending {
        rows.reverse();
    }
}

/// Who put a track into the playlist it is in, or nothing where no one is named.
pub fn contributor(track: &Track) -> &str {
    track
        .meta
        .added_by
        .as_ref()
        .map(|added| added.name.as_str())
        .unwrap_or_default()
}

/// Whether an in-page search for `query`, already lowercased, finds the track by its name, artists,
/// album or who added it.
pub fn hits(track: &Track, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }

    [&*track.name, &*track.artists, &*track.album]
        .into_iter()
        .chain(std::iter::once(contributor(track)))
        .any(|field| holds(field, query))
}

/// Whether `value` lies within a range filter, both ends kept.
pub fn within(value: f32, (low, high): (f32, f32)) -> bool {
    value >= low - ROOM && value <= high + ROOM
}
