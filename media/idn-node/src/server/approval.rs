//! Which programs may use the machine's identity (§N.8.1): approved, blocked, or waiting
//! for the operator.

use super::*;

impl NodeCore {
    /// Where the program at `exe` stands (§N.8.1).
    pub fn approval(&self, exe: &str) -> Approval {
        let s = self.settings();
        let rule = (!exe.is_empty())
            .then(|| s.programs.iter().find(|r| super::same_path(&r.path, exe)))
            .flatten();
        // (A block holds by itself: with approval off the rule was written, answered as
        // done, and the program connected all the same.)
        if rule.is_some_and(|r| !r.allow) {
            return Approval::Blocked;
        }
        if !s.approve_programs {
            return Approval::Allowed;
        }
        if !exe.is_empty() {
            if rule.is_some() {
                return Approval::Allowed;
            }
            if installed_with_node(exe) {
                return Approval::Allowed;
            }
        }
        Approval::Pending
    }
}
