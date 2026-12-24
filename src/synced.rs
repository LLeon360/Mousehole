//! Settings that several computers keep in step. Each is a value with the time a user chose it,
//! and the newer choice wins. This module holds that rule, so that every such setting decides the
//! same way; the services that own the settings decide what to send and when.
//!
//! The times come from the clocks of different computers, so a clock that is off by minutes can
//! make an older choice win.

use std::collections::BTreeMap;

/// A value, and when a user chose it in milliseconds since the Unix epoch, 0 if nobody has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Synced<T> {
    pub(crate) value: T,
    pub(crate) changed_at: u64,
}

impl<T> Synced<T> {
    pub(crate) const fn new(value: T, changed_at: u64) -> Self {
        Self { value, changed_at }
    }
}

/// Which of two different values from the same time is right. Both computers have to come to the
/// same answer, or they keep answering each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tie {
    Ours,
    Theirs,
}

/// What to do with a value that a peer sent.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// both computers already agree
    Agree,
    /// the peer chose later: do as it says
    Adopt,
    /// we chose later: tell the peer
    Assert,
}

/// Whether what a peer sent replaces what is known here. That is also the case for the same value
/// with a later time, which has to be remembered to win over choices made before it.
pub(crate) fn supersedes<T: PartialEq>(ours: &Synced<T>, theirs: &Synced<T>, tie: Tie) -> bool {
    theirs.changed_at > ours.changed_at
        || (theirs.changed_at == ours.changed_at
            && theirs.value != ours.value
            && tie == Tie::Theirs)
}

/// Like [`supersedes`], for a setting where the peer is told if it is behind.
pub(crate) fn judge<T: PartialEq>(ours: &Synced<T>, theirs: &Synced<T>, tie: Tie) -> Verdict {
    if ours.value == theirs.value {
        Verdict::Agree
    } else if supersedes(ours, theirs, tie) {
        Verdict::Adopt
    } else {
        Verdict::Assert
    }
}

/// Like [`supersedes`], for a value that also reaches a computer through a third one. It then does
/// not matter who sent it, and a tie goes to the larger value.
pub(crate) fn newer_or_larger<T: Ord>(ours: &Synced<T>, theirs: &Synced<T>) -> bool {
    (theirs.changed_at, &theirs.value) > (ours.changed_at, &ours.value)
}

/// Values that every computer keeps for all of them, so that each can pass on what it has learned
/// to computers that are not connected to the one that chose it.
///
/// A computer passes on a value only if [`Replica::merge`] says that it was news. A value can
/// therefore not go around in a circle.
#[derive(Clone, Debug)]
pub(crate) struct Replica<K, V>(BTreeMap<K, Synced<V>>);

impl<K, V> Default for Replica<K, V> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<K: Ord, V: Ord + Clone> Replica<K, V> {
    pub(crate) fn get(&self, key: &K) -> Option<&Synced<V>> {
        self.0.get(key)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &Synced<V>)> {
        self.0.iter()
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns whether the value was news.
    pub(crate) fn merge(&mut self, key: K, theirs: Synced<V>) -> bool {
        if (self.0.get(&key)).is_some_and(|ours| !newer_or_larger(ours, &theirs)) {
            return false;
        }
        self.0.insert(key, theirs);
        true
    }

    /// The user of this computer chose a value.
    pub(crate) fn choose(&mut self, key: K, value: V) {
        let previous = self.0.get(&key).map_or(0, |s| s.changed_at);
        self.0
            .insert(key, Synced::new(value, time_of_choice(previous)));
    }
}

/// The time to save for a setting that the user has just changed, in milliseconds since the Unix
/// epoch. It is later than `previous`, the time of the last change: that one may come from a
/// computer whose clock was ahead, and would win over every change until then otherwise.
pub(crate) fn time_of_choice(previous: u64) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    now.max(previous.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at<T>(value: T, changed_at: u64) -> Synced<T> {
        Synced::new(value, changed_at)
    }

    #[test]
    fn the_newer_choice_wins_and_ties_go_one_way() {
        assert_eq!(judge(&at(1, 5), &at(1, 9), Tie::Ours), Verdict::Agree);
        assert_eq!(judge(&at(1, 5), &at(2, 9), Tie::Ours), Verdict::Adopt);
        assert_eq!(judge(&at(1, 9), &at(2, 5), Tie::Theirs), Verdict::Assert);
        assert_eq!(judge(&at(1, 0), &at(2, 0), Tie::Ours), Verdict::Assert);
        assert_eq!(judge(&at(2, 0), &at(1, 0), Tie::Theirs), Verdict::Adopt);
        assert!(supersedes(&at(1, 5), &at(1, 9), Tie::Ours));
        assert!(!supersedes(&at(1, 5), &at(1, 5), Tie::Theirs));
    }

    #[test]
    fn a_value_passed_around_is_news_only_once_and_all_end_up_alike() {
        let (mut a, mut b) = (Replica::default(), Replica::default());
        assert!(a.merge("pc", at(1, 5)));
        assert!(b.merge("pc", at(2, 5)));
        assert!(!b.merge("pc", at(1, 5)));
        assert!(a.merge("pc", at(2, 5)));
        assert!(!a.merge("pc", at(2, 5)));
        assert!(!a.merge("pc", at(9, 4)));
        assert_eq!(a.get(&"pc"), b.get(&"pc"));
    }

    #[test]
    fn a_choice_is_newer_than_the_last_one_even_if_that_is_in_the_future() {
        let now = time_of_choice(0);
        assert!(now > 1_700_000_000_000);
        let future = now + 1_000_000_000;
        assert_eq!(time_of_choice(future), future + 1);
        assert_eq!(time_of_choice(u64::MAX), u64::MAX);
    }
}
