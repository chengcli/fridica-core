//! Deterministic decisions. The caller supplies time and authenticated observations.
//! A cursor belongs to one installation and one binding, never a remote Jira lease.
pub mod campaign;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Matching the URL alone does not detect a pause/resume or A → B → A.
/// A poll may only publish while its exact claim is current.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WatchCursor {
    pub generation: u64,
    pub sequence: u64,
}

impl WatchCursor {
    pub fn invalidate(self) -> Result<Self> {
        Ok(Self {
            generation: self
                .generation
                .checked_add(1)
                .context("watch generation exhausted")?,
            sequence: 0,
        })
    }

    pub fn claim(self) -> Result<Self> {
        Ok(Self {
            sequence: self
                .sequence
                .checked_add(1)
                .context("watch sequence exhausted")?,
            ..self
        })
    }

    pub fn accepts(self, claim: Self, active: bool) -> bool {
        active && claim.sequence != 0 && self == claim
    }
}

/// A single incomplete observation cannot retire a watch, withdraw a
/// pending request, or establish the absence of an issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    Complete,
    Truncated,
    Uncertain,
    Invalid,
    Inconsistent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    Retry(Coverage),
    Continue,
    Retire,
}

pub fn observe(coverage: Coverage, total: usize, open: usize) -> Observation {
    if coverage != Coverage::Complete {
        Observation::Retry(coverage)
    } else if open > total {
        Observation::Retry(Coverage::Inconsistent)
    } else if total > 0 && open == 0 {
        Observation::Retire
    } else {
        Observation::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchwake_transitions() {
        let claim = WatchCursor::default().claim().unwrap();
        assert!(claim.accepts(claim, true));
        assert!(!claim.accepts(claim, false));
        let resumed = claim
            .invalidate()
            .unwrap()
            .invalidate()
            .unwrap()
            .claim()
            .unwrap();
        assert!(!resumed.accepts(claim, true));
        assert!(!claim.claim().unwrap().accepts(claim, true));
        for coverage in [
            Coverage::Invalid,
            Coverage::Uncertain,
            Coverage::Truncated,
            Coverage::Inconsistent,
        ] {
            assert_eq!(observe(coverage, 1, 0), Observation::Retry(coverage));
        }
        assert_eq!(observe(Coverage::Complete, 1, 0), Observation::Retire);
        assert_eq!(observe(Coverage::Complete, 0, 0), Observation::Continue);
    }
}
