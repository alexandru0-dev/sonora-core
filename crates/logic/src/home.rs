//! What the home page is made of: the provider's shelves without their empty cards, the shelves
//! Sonora adds among them and the Quick picks mixed from the library.

use std::collections::HashSet;
use std::time::Duration;

use music::{Album, GenreDetail, GenreItem, GenreSection, ItemId, SectionLink, Track, TrackId};

const GROUP_SIZE: usize = 10;
const LIMIT: usize = GROUP_SIZE * 3;

/// How long to wait before asking for the feed again after nothing of it arrived, per try;
/// a provider that answers 503 for a moment is usually back by the second one.
pub const RETRIES: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// How many rows Quick picks holds at most: the provider's own recent items first, then its
/// picks up to here.
pub const PICKS_LIMIT: usize = 30;

/// How many of the provider's recent items lead Quick picks at most, whatever the provider
/// lists.
pub const RECENT_LIMIT: usize = 10;

/// How many cards a shelf holds that Sonora adds to the provider's feed.
pub const ADDED_LIMIT: usize = 20;

/// Where an added shelf goes when the feed has no shelf to follow: after the provider's first.
pub const ADDED_PLACE: usize = 1;

/// The Fluent keys the added shelves are titled with, the names of the pages they open.
pub const RELEASES_TITLE: &str = "nav-releases";
pub const EDITORS_TITLE: &str = "nav-new";

/// Whether a card has nothing to show yet, as a playlist does that came without its name.
pub fn blank(item: &GenreItem) -> bool {
    match item {
        GenreItem::Playlist(playlist) => playlist.name.is_empty(),
        _ => false,
    }
}

/// The shelves without their blank cards, and without the shelves that leaves empty.
pub fn pruned(sections: &[GenreSection]) -> Vec<GenreSection> {
    sections
        .iter()
        .filter_map(|section| {
            let items: Vec<GenreItem> = section
                .items
                .iter()
                .filter(|item| !blank(item))
                .cloned()
                .collect();

            (!items.is_empty()).then(|| GenreSection {
                title: section.title.clone(),
                items,
                more: section.more.clone(),
            })
        })
        .collect()
}

/// The shelf of editors' picks a provider's page of them makes: what the page leads with, or
/// its first shelf when it leads with nothing. `None` for a page with neither.
pub fn editors_shelf(detail: GenreDetail) -> Option<GenreSection> {
    let mut items: Vec<GenreItem> = detail
        .featured
        .into_iter()
        .map(|featured| featured.item)
        .collect();
    if items.is_empty() {
        items = detail
            .sections
            .into_iter()
            .find(|section| !section.items.is_empty())?
            .items;
    }
    items.truncate(ADDED_LIMIT);

    Some(GenreSection {
        title: EDITORS_TITLE.to_owned(),
        items,
        more: Some(SectionLink::Picks),
    })
}

/// A mix of the library for a provider that picks nothing itself: the latest songs, some at random
/// and some by artists not among them yet. The same `seed` gives the same mix.
pub fn mixed_tracks(tracks: &[Track], seed: u64) -> Vec<Track> {
    let mut random = fastrand::Rng::with_seed(seed);
    let mut selected = tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| track.playable && track.id.is_some())
        .map(|(index, _)| index)
        .take(GROUP_SIZE)
        .collect::<Vec<_>>();
    let recent = selected.iter().copied().collect::<HashSet<_>>();
    let mut remaining = tracks
        .iter()
        .enumerate()
        .filter(|(index, track)| track.playable && track.id.is_some() && !recent.contains(index))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    random.shuffle(&mut remaining);

    let random_count = GROUP_SIZE.min(remaining.len());
    selected.extend(remaining.drain(..random_count));

    let mut artists = selected
        .iter()
        .map(|index| artist_key(&tracks[*index]))
        .collect::<HashSet<_>>();
    let mut fallback = Vec::new();
    let mut diverse_count = 0;
    for index in remaining {
        if diverse_count < GROUP_SIZE && artists.insert(artist_key(&tracks[index])) {
            selected.push(index);
            diverse_count += 1;
        } else {
            fallback.push(index);
        }
    }

    selected.extend(fallback.into_iter().take(LIMIT - selected.len()));
    let mut mixed = selected
        .into_iter()
        .map(|index| tracks[index].clone())
        .collect::<Vec<_>>();
    random.shuffle(&mut mixed);
    mixed
}

fn artist_key(track: &Track) -> &str {
    track
        .artist_refs
        .first()
        .map(|artist| {
            artist
                .id
                .as_ref()
                .map(ItemId::as_str)
                .unwrap_or(&artist.name)
        })
        .unwrap_or(&track.artists)
}

/// The page made of the provider's `sections`, with the new releases and the editors' picks among
/// them unless the provider has a shelf of its own that opens their page. `drawn` is the page the
/// listener looks at. A shelf already drawn there stays where it is with the cards it has, and one
/// that only arrives now goes to the end, so nothing moves under their eyes. Without it each goes
/// to its place near the top.
pub fn composed(
    sections: &[GenreSection],
    released: &[Album],
    editors: Option<&GenreSection>,
    drawn: Option<&[GenreSection]>,
) -> Vec<GenreSection> {
    let mut page = sections.to_vec();
    let releases = (!released.is_empty()).then(|| GenreSection {
        title: RELEASES_TITLE.to_owned(),
        items: released
            .iter()
            .take(ADDED_LIMIT)
            .cloned()
            .map(GenreItem::Album)
            .collect(),
        more: Some(SectionLink::Releases),
    });

    let place = |link: &SectionLink| {
        drawn?
            .iter()
            .position(|section| section.more.as_ref() == Some(link))
    };
    let shown = drawn.unwrap_or_default();
    // The drawn ones go back first and from the top down, so each lands where it was.
    let mut added = [
        (SectionLink::Releases, releases),
        (SectionLink::Picks, editors.cloned()),
    ]
    .map(|(link, added)| (place(&link), link, added));
    added.sort_by_key(|(place, ..)| place.unwrap_or(usize::MAX));
    for (place, link, added) in added {
        let link = Some(link);
        if page.iter().any(|section| section.more == link) {
            continue;
        }
        match (place, added) {
            (Some(at), _) => page.insert(at.min(page.len()), shown[at].clone()),
            (None, None) => {}
            (None, Some(added)) if drawn.is_some() => page.push(added),
            (None, Some(added)) => {
                // The editors' picks follow the new releases, whichever of the two put
                // that shelf on the page.
                let at = page
                    .iter()
                    .position(|section| section.more == Some(SectionLink::Releases))
                    .map_or(ADDED_PLACE, |at| at + 1);
                page.insert(at.min(page.len()), added);
            }
        }
    }
    page
}

/// What Quick picks shows: the recent items, then the picks that are not among them already, up to
/// [`PICKS_LIMIT`].
pub fn quick_picks(recent: &[GenreItem], picks: &[Track]) -> Vec<GenreItem> {
    let mut quick_picks = recent.to_vec();
    let played: HashSet<&TrackId> = recent
        .iter()
        .filter_map(|item| match item {
            GenreItem::Track(track) => track.id.as_ref(),
            _ => None,
        })
        .collect();
    let room = PICKS_LIMIT.saturating_sub(quick_picks.len());
    let picks: Vec<GenreItem> = picks
        .iter()
        .filter(|track| track.id.as_ref().is_none_or(|id| !played.contains(id)))
        .take(room)
        .cloned()
        .map(GenreItem::Track)
        .collect();
    quick_picks.extend(picks);
    quick_picks.truncate(PICKS_LIMIT);
    quick_picks
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use music::{ArtistRef, ItemId, Track, TrackId};

    use super::{GROUP_SIZE, LIMIT, mixed_tracks};

    fn track(index: usize, artist: usize, playable: bool) -> Track {
        Track {
            id: Some(TrackId::from(format!("track-{index}"))),
            name: format!("Track {index}"),
            playable,
            artists: format!("Artist {artist}").into(),
            artist_refs: std::sync::Arc::from([ArtistRef {
                name: format!("Artist {artist}"),
                id: Some(ItemId::provider(format!("artist-{artist}"))),
                channel: false,
            }]),
            duration: Duration::from_secs(180),
            ..Default::default()
        }
    }

    #[test]
    fn mixed_selection_is_stable_and_has_no_duplicates() {
        let tracks = (0..60)
            .map(|index| track(index, index, true))
            .collect::<Vec<_>>();

        let first = mixed_tracks(&tracks, 42);
        let second = mixed_tracks(&tracks, 42);
        let ids = first
            .iter()
            .filter_map(|track| track.id.as_ref())
            .collect::<HashSet<_>>();

        assert_eq!(first, second);
        assert_eq!(first.len(), LIMIT);
        assert_eq!(ids.len(), LIMIT);
        for index in 0..GROUP_SIZE {
            let expected = format!("track-{index}");
            assert!(first.iter().any(|track| track.has_id(&expected)));
        }
    }

    #[test]
    fn mixed_selection_excludes_unavailable_tracks() {
        let tracks = (0..50)
            .map(|index| track(index, index, index % 2 == 0))
            .collect::<Vec<_>>();

        let selected = mixed_tracks(&tracks, 7);

        assert_eq!(selected.len(), 25);
        assert!(selected.iter().all(|track| track.playable));
    }

    #[test]
    fn mixed_selection_adds_artist_variety() {
        let tracks = (0..64)
            .map(|index| track(index, index.saturating_sub(23), true))
            .collect::<Vec<_>>();

        let selected = mixed_tracks(&tracks, 99);
        let artists = selected
            .iter()
            .map(|track| &track.artists)
            .collect::<HashSet<_>>();

        assert!(artists.len() > GROUP_SIZE);
    }
}
