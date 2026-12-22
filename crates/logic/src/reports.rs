//! Reports of what plays on their way to the provider that served it.

use std::collections::VecDeque;

use music::Report;

/// Drops every progress report that is not the last in `batch`, since a later report carries a
/// newer position. Starts, pauses and stops stay, in their order.
pub fn drop_overtaken<T>(batch: &mut VecDeque<T>, report: impl Fn(&T) -> Report) {
    let last = batch.len().saturating_sub(1);
    let mut index = 0;
    batch.retain(|item| {
        let keep = index == last || report(item) != Report::Progress;
        index += 1;
        keep
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overtaken_progress_is_dropped() {
        use Report::*;
        let mut batch = VecDeque::from([Playing, Progress, Progress, Paused, Playing, Progress]);
        drop_overtaken(&mut batch, |report| *report);
        assert_eq!(batch, [Playing, Paused, Playing, Progress]);

        let mut batch = VecDeque::from([Progress, Progress, Stopped]);
        drop_overtaken(&mut batch, |report| *report);
        assert_eq!(batch, [Stopped]);

        let mut batch = VecDeque::from([Progress]);
        drop_overtaken(&mut batch, |report| *report);
        assert_eq!(batch, [Progress]);
    }
}
