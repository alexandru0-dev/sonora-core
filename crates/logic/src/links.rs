//! The universal links of sono.rs, which open a song on whatever service a friend has.

use music::SongRef;
use music::universal::{self, Lookup};

/// How many sono.rs links are kept before the oldest asks start over.
pub const UNIVERSAL_KEPT: usize = 256;

/// The universal link of a song whose ISRC is known and that has no `address` on a public
/// service, which needs no lookup. A song with an address is asked for, since its service may
/// list a hidden copy under an ISRC sono.rs cannot find.
pub fn instant(lookup: &Lookup, address: Option<&str>) -> Option<String> {
    match (lookup, address) {
        (
            Lookup::Song(SongRef {
                isrc: Some(isrc), ..
            }),
            None,
        ) => Some(universal::song_link(isrc)),
        _ => None,
    }
}

/// What a sono.rs lookup is remembered by: the provider link when there is one, else the name.
pub fn universal_key(lookup: &Lookup, address: Option<&str>) -> String {
    match address {
        Some(address) => address.to_owned(),
        None => format!("{lookup:?}"),
    }
}
