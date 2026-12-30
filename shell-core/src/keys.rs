//! The keys typed while a job is being started (OD492). The terminal's signal goes to the members its foreground group has at that
//! moment; a program placed afterwards has not had it, and the shell sends it on once the job is all there.

use proto::console::owner;

/// The keys, besides Ctrl-C, that signal the foreground group, as the terminal tells of them, and their signals: the escape, Ctrl-\ and
/// Ctrl-Z.
const GROUP_KEYS: [(u32, u32); 3] = [
    (owner::ESCAPE, 9),
    (owner::QUIT, 3),
    (owner::SUSPEND, SIGTSTP),
];

const SIGTSTP: u32 = 20;

/// For each of [`GROUP_KEYS`], how many of the job's members had been placed when it was first typed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EarlyKeys([Option<usize>; 3]);

impl EarlyKeys {
    /// The terminal's news while a job is being started, `placed` members so far.
    pub fn hear(&mut self, news: u32, placed: usize) {
        for (at, (bit, _)) in self.0.iter_mut().zip(GROUP_KEYS) {
            if news & bit != 0 {
                at.get_or_insert(placed);
            }
        }
    }

    /// The job's members are in a new group: what was typed before reached none of them.
    pub fn regrouped(&mut self) {
        for at in &mut self.0 {
            *at = at.map(|_| 0);
        }
    }

    /// The `(member, signal)` still to be sent, the job's `members` all placed. No stop once the terminal is gone (`hung`): the job has
    /// just been continued to end of its hang-up, and nobody would continue one stopped now.
    pub fn resend(self, members: &[u32], hung: bool) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.0
            .into_iter()
            .zip(GROUP_KEYS)
            .filter(move |&(_, (_, sig))| sig != SIGTSTP || !hung)
            .filter_map(|(from, (_, sig))| Some((members.get(from?..)?, sig)))
            .flat_map(|(late, sig)| late.iter().map(move |&p| (p, sig)))
    }

    /// Whether `sig`, sent to a member by [`EarlyKeys::resend`], stops it.
    pub fn stops(sig: u32) -> bool {
        sig == SIGTSTP
    }
}
