//! Which programs may use the machine's identity (§N.8.1): approved, blocked, or waiting
//! for the operator.

use super::*;

impl NodeCore {
    /// Where the program at `exe` stands (§N.8.1).
    pub fn approval(&self, exe: &str) -> Approval {
        let s = self.settings();
        if !s.approve_programs {
            return Approval::Allowed;
        }
        if !exe.is_empty() {
            if let Some(r) = s.programs.iter().find(|r| super::same_path(&r.path, exe)) {
                return if r.allow {
                    Approval::Allowed
                } else {
                    Approval::Blocked
                };
            }
            if installed_with_node(exe) {
                return Approval::Allowed;
            }
        }
        Approval::Pending
    }
}
