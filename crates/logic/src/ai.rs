//! Songs a streaming service marks as made by AI: which of the coming ones to ask it about, what it
//! answered and how a batch is sifted before it plays.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use music::features::AiMarks;
use music::{Track, TrackId};

/// How many of the songs coming up are checked at a time. The rest are checked as the queue
/// moves toward them, so a long playlist costs no more than the stretch about to play.
const LOOKAHEAD: usize = 100;
/// How long the service may take to say which songs are made by AI. A station waits for the
/// answer before it starts, so a stalled lookup gives up and the music plays unfiltered.
const ASK_TIMEOUT: Duration = Duration::from_secs(30);

/// A song asked about, with what the services judge it by beside its id. A copy restored
/// from an older saved queue may lack its date or its AI flag, so a fresh copy that has them is
/// asked about again.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Asked {
    id: TrackId,
    dated: bool,
    flagged: bool,
}

impl Asked {
    fn of(track: &Track, id: &TrackId) -> Self {
        Self {
            id: id.clone(),
            dated: track.release_date.is_some(),
            flagged: track.meta.ai,
        }
    }
}

/// The ids of those `tracks` that `marks` says are made by AI, failing when the service takes
/// longer than [`ASK_TIMEOUT`] to answer.
pub async fn ask(marks: &dyn AiMarks, tracks: &[Track]) -> anyhow::Result<Vec<TrackId>> {
    tokio::time::timeout(ASK_TIMEOUT, marks.made_by_ai(tracks))
        .await
        .map_err(|_| anyhow::anyhow!("the service took too long to mark songs made by ai"))?
}

/// Leaves out of `tracks` the ones `marks` says are made by AI, for a batch that may start playing
/// before the queue is looked at. Without marks it leaves them all, and so it does when the
/// service cannot answer, since a failed ask is no reason to stop the music.
pub async fn drop_marked(marks: Option<Arc<dyn AiMarks>>, tracks: &mut Vec<Track>) {
    let Some(marks) = marks else {
        return;
    };
    match ask(&*marks, tracks).await {
        Ok(made_by_ai) => {
            tracks.retain(|track| track.id.as_ref().is_none_or(|id| !made_by_ai.contains(id)))
        }
        Err(error) => log::warn!("ai filter: cannot read the service's marks: {error:#}"),
    }
}

/// What the services answered for each song asked about, true when it is made by AI.
#[derive(Default)]
pub struct Verdicts(HashMap<Asked, bool>);

/// The coming songs as [`Verdicts`] sorts them.
#[derive(Default)]
pub struct Sifted {
    /// The songs known to be made by AI, to take out of the queue.
    pub known: Vec<TrackId>,
    /// The songs nobody has answered for, to ask the service about.
    pub unknown: Vec<Track>,
    /// What `unknown` was asked under, which [`Verdicts::settle`] takes with the answer.
    pub asked: HashSet<Asked>,
}

impl Verdicts {
    /// Sorts the first songs of `upcoming` by what the services said of them. A file or an
    /// internet radio station is no song of a provider's and is left out.
    pub fn sift<'a>(&self, upcoming: impl Iterator<Item = &'a Track>) -> Sifted {
        let mut sifted = Sifted::default();
        for track in upcoming.take(LOOKAHEAD) {
            let Some(id) = track.id.as_ref() else {
                continue;
            };
            if id.provider().is_none() {
                continue;
            }
            let key = Asked::of(track, id);
            match self.0.get(&key) {
                Some(true) => sifted.known.push(id.clone()),
                Some(false) => {}
                None if sifted.asked.insert(key) => sifted.unknown.push(track.clone()),
                None => {}
            }
        }
        sifted
    }

    /// Takes in the answer for `asked`, of which `made_by_ai` are the marked ones.
    pub fn settle(&mut self, asked: HashSet<Asked>, made_by_ai: &[TrackId]) {
        for key in asked {
            let marked = made_by_ai.contains(&key.id);
            self.0.insert(key, marked);
        }
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}
