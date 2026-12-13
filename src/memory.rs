//! A thread's pinned memory: what every parent turn and every forked worker
//! sees whatever the thread's length, above the rolling history window.
//!
//! - The **charter** is the thread's root post and the starter's
//!   continuation posts (their own follow-ups before anyone else posts). It
//!   is derived from the stored messages, never written by a model, so it
//!   cannot drift from what was posted and moves with the thread's messages
//!   when the thread is archived and restored.
//! - The **ledger** holds keyed entries the parent (or the owner) writes:
//!   standing requests, owner rulings and commitments. An entry is kept until
//!   it is retired; nothing ages it out the way the newest-20 decisions do.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Continuation posts kept in a charter, after the root.
pub const MAX_CONTINUATIONS: usize = 3;
/// A continuation is posted within this many seconds of the previous post.
pub const CONTINUATION_WINDOW: f64 = 300.;
/// Pinned budget of the charter in characters (root and continuations).
pub const CHARTER_CAP: usize = 12000;
/// Pinned budget of the ledger in characters.
pub const LEDGER_CAP: usize = 4000;
/// Longest ledger entry text, in characters.
pub const ENTRY_TEXT_CAP: usize = 600;
/// Most ledger entries a single decision may write.
pub const MAX_OPS: usize = 12;
/// The kind of the `thread_memory` rows that hold ledger entries.
pub const LEDGER_ROW: &str = "ledger";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Continuation {
    pub ts: String,
    pub text: String,
}

/// The thread's opening, as posted.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Charter {
    pub root_ts: String,
    pub author: String,
    /// The root was posted from the owner's account (by hand or by the
    /// owner's own agent).
    pub author_is_owner: bool,
    /// The root was posted by an agent (Fridica metadata present), not typed.
    pub generated: bool,
    pub text: String,
    pub continuations: Vec<Continuation>,
    /// Set when the charter was cut to fit [`CHARTER_CAP`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}
fn seconds(ts: &str) -> Option<f64> {
    ts.parse::<f64>().ok().filter(|t| t.is_finite())
}

/// The charter of a thread from its opening messages, oldest first, in the
/// shape the store gives history (`ts`, `sender`, `text`, `meta`). `None`
/// when the root itself is not among them.
pub fn charter(root_ts: &str, opening: &[Value], owner: &str) -> Option<Charter> {
    let mut messages = opening.iter();
    let root = messages.find(|m| text(&m["ts"]) == root_ts)?;
    let author = text(&root["sender"]).to_owned();
    let mut charter = Charter {
        root_ts: root_ts.to_owned(),
        author_is_owner: !owner.is_empty() && author == owner,
        generated: !root["meta"].is_null(),
        text: text(&root["text"]).to_owned(),
        author,
        ..Charter::default()
    };
    let mut previous = seconds(root_ts);
    for m in messages {
        // The opening ends at the first post by anyone else, or by an agent.
        if text(&m["sender"]) != charter.author || !m["meta"].is_null() {
            break;
        }
        let at = seconds(text(&m["ts"]));
        let close =
            matches!((previous, at), (Some(p), Some(a)) if a >= p && a - p <= CONTINUATION_WINDOW);
        if !close || charter.continuations.len() >= MAX_CONTINUATIONS {
            break;
        }
        previous = at;
        charter.continuations.push(Continuation {
            ts: text(&m["ts"]).to_owned(),
            text: text(&m["text"]).to_owned(),
        });
    }
    Some(charter)
}

impl Charter {
    /// The timestamps the charter carries, so a history window can leave
    /// them out instead of showing them twice.
    pub fn timestamps(&self) -> Vec<&str> {
        std::iter::once(self.root_ts.as_str())
            .chain(self.continuations.iter().map(|c| c.ts.as_str()))
            .collect()
    }
    pub fn chars(&self) -> usize {
        self.text.chars().count()
            + self
                .continuations
                .iter()
                .map(|c| c.text.chars().count() + 40)
                .sum::<usize>()
            + 120
    }
    /// Fit within `cap` characters: drop continuations from the newest, then
    /// cut the newest remaining continuation's text, and only then the root's.
    pub fn bounded(mut self, cap: usize) -> Self {
        while self.chars() > cap && !self.continuations.is_empty() {
            let over = self.chars() - cap;
            let last = self.continuations.last_mut().expect("non-empty");
            let len = last.text.chars().count();
            if len > over + 200 {
                last.text = cut(&last.text, len - over);
                self.truncated = true;
                break;
            }
            self.continuations.pop();
            self.truncated = true;
        }
        if self.chars() > cap {
            let over = self.chars() - cap;
            let len = self.text.chars().count();
            self.text = cut(&self.text, len.saturating_sub(over));
            self.truncated = true;
        }
        self
    }
}

fn cut(text: &str, keep: usize) -> String {
    let total = text.chars().count();
    if total <= keep {
        return text.to_owned();
    }
    let marker =
        format!("\n[… charter cut to fit the context budget: first {keep} of {total} characters]");
    let kept: String = text
        .chars()
        .take(keep.saturating_sub(marker.chars().count()))
        .collect();
    format!("{}{marker}", kept.trim_end())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// Something asked of this agent that stands until it is done.
    #[default]
    Request,
    /// An owner ruling: a decision only the owner makes.
    Ruling,
    /// Something this agent or someone in the thread undertook to do.
    Commitment,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    #[default]
    Open,
    Done,
}

/// One ledger entry, as written (the store adds the revision).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Entry {
    /// Stable key, such as `jira_tracking` or a ruling id.
    pub key: String,
    pub kind: EntryKind,
    pub text: String,
    pub status: EntryStatus,
    /// The Slack timestamp the entry comes from, when there is one.
    pub source_ts: String,
    /// Issue keys, PR numbers, links.
    pub refs: Vec<String>,
}

/// What a decision changes in the ledger.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ops {
    pub upsert: Vec<Entry>,
    /// Keys of entries that no longer apply (fulfilled long ago, superseded,
    /// withdrawn). Retired entries leave the pinned memory.
    pub retire: Vec<String>,
}
impl Ops {
    pub fn is_empty(&self) -> bool {
        self.upsert.is_empty() && self.retire.is_empty()
    }
    /// Clean the operations a model returned: trimmed keys of at most 80
    /// characters from `[A-Za-z0-9._:-]`, text within [`ENTRY_TEXT_CAP`], at
    /// most [`MAX_OPS`] in all. Invalid entries are dropped, with a reason.
    pub fn validated(self) -> (Self, Vec<String>) {
        let mut errors = vec![];
        let valid = |key: &str| {
            !key.is_empty()
                && key.len() <= 80
                && key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        };
        let mut upsert = vec![];
        for mut e in self.upsert {
            e.key = e.key.trim().to_owned();
            e.text = e.text.trim().to_owned();
            if !valid(&e.key) || e.text.is_empty() {
                errors.push(format!(
                    "memory entry {:?} dropped: invalid key or empty text",
                    e.key
                ));
                continue;
            }
            if e.text.chars().count() > ENTRY_TEXT_CAP {
                e.text = e.text.chars().take(ENTRY_TEXT_CAP - 1).collect::<String>() + "…";
            }
            e.refs.truncate(8);
            upsert.push(e);
        }
        let mut retire: Vec<String> = self
            .retire
            .into_iter()
            .map(|k| k.trim().to_owned())
            .filter(|k| valid(k))
            .collect();
        retire.retain(|k| !upsert.iter().any(|e| &e.key == k));
        let total = upsert.len() + retire.len();
        if total > MAX_OPS {
            errors.push(format!(
                "memory: {total} operations, only the first {MAX_OPS} kept"
            ));
            upsert.truncate(MAX_OPS);
            retire.truncate(MAX_OPS - upsert.len());
        }
        (Self { upsert, retire }, errors)
    }
}

/// A stored ledger entry, latest revision.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stored {
    #[serde(flatten)]
    pub entry: Entry,
    pub revision: i64,
    pub actor: String,
    pub updated: f64,
}

/// The ledger as pinned: open entries first (oldest first), then done ones
/// (newest first) while they fit [`LEDGER_CAP`]. Returns the kept entries and
/// how many were left out.
pub fn bounded_ledger(entries: &[Stored], cap: usize) -> (Vec<Stored>, usize) {
    let mut open: Vec<&Stored> = entries
        .iter()
        .filter(|e| e.entry.status == EntryStatus::Open)
        .collect();
    open.sort_by(|a, b| a.updated.total_cmp(&b.updated));
    let mut done: Vec<&Stored> = entries
        .iter()
        .filter(|e| e.entry.status == EntryStatus::Done)
        .collect();
    done.sort_by(|a, b| b.updated.total_cmp(&a.updated));
    let mut kept = vec![];
    let mut used = 0;
    for e in open.into_iter().chain(done) {
        let size = size(e);
        if used + size > cap {
            continue;
        }
        used += size;
        kept.push(e.clone());
    }
    let left = entries.len() - kept.len();
    (kept, left)
}
fn size(e: &Stored) -> usize {
    e.entry.key.len()
        + e.entry.text.chars().count()
        + e.entry.refs.iter().map(|r| r.len() + 3).sum::<usize>()
        + 60
}

/// The pinned memory a turn carries: `session.memory`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pinned {
    pub charter: Option<Charter>,
    pub ledger: Vec<Stored>,
    /// Ledger entries left out to fit [`LEDGER_CAP`].
    #[serde(skip_serializing_if = "is_zero")]
    pub ledger_omitted: usize,
}
fn is_zero(n: &usize) -> bool {
    *n == 0
}
impl Pinned {
    /// The pinned memory of a thread, each part within its cap.
    pub fn build(charter: Option<Charter>, ledger: &[Stored]) -> Self {
        let (ledger, ledger_omitted) = bounded_ledger(ledger, LEDGER_CAP);
        Self {
            charter: charter.map(|c| c.bounded(CHARTER_CAP)),
            ledger,
            ledger_omitted,
        }
    }
    /// Bound again for a smaller context: the charter within
    /// `min(charter_cap, CHARTER_CAP)` characters, the ledger within
    /// `min(ledger_cap, LEDGER_CAP)`.
    pub fn fit(self, charter_cap: usize, ledger_cap: usize) -> Self {
        let stored: Vec<Stored> = self.ledger;
        let (ledger, left) = bounded_ledger(&stored, ledger_cap.min(LEDGER_CAP));
        Self {
            charter: self
                .charter
                .map(|c| c.bounded(charter_cap.min(CHARTER_CAP))),
            ledger,
            ledger_omitted: self.ledger_omitted + left,
        }
    }
    /// Leave out of `history` the messages the charter carries.
    pub fn dedupe(&self, history: &[Value]) -> Vec<Value> {
        let Some(charter) = &self.charter else {
            return history.to_vec();
        };
        let pinned = charter.timestamps();
        history
            .iter()
            .filter(|m| !pinned.contains(&text(&m["ts"])))
            .cloned()
            .collect()
    }
    pub fn from_session(session: &Value) -> Self {
        serde_json::from_value(session["memory"].clone()).unwrap_or_default()
    }
    pub fn is_empty(&self) -> bool {
        self.charter.is_none() && self.ledger.is_empty()
    }
    /// Characters it takes in a prompt.
    pub fn chars(&self) -> usize {
        self.charter.as_ref().map_or(0, Charter::chars)
            + self.ledger.iter().map(size).sum::<usize>()
    }
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(ts: &str, sender: &str, text: &str) -> Value {
        json!({"ts":ts,"sender":sender,"text":text,"meta":null})
    }

    #[test]
    fn the_charter_is_the_root_and_the_starters_follow_ups() {
        let opening = [
            m(
                "100.0",
                "U1",
                "Root: build it and track this project in Jira.",
            ),
            m("110.0", "U1", "1/2 contract"),
            m("120.0", "U1", "2/2 code map"),
            m("130.0", "U2", "Ack, lane 3."),
            m("140.0", "U1", "Later post, not part of the opening."),
        ];
        let c = charter("100.0", &opening, "U1").unwrap();
        assert!(c.author_is_owner && !c.generated);
        assert_eq!(c.continuations.len(), 2);
        assert_eq!(c.timestamps(), vec!["100.0", "110.0", "120.0"]);
        assert!(!charter("100.0", &opening, "U2").unwrap().author_is_owner);
        assert_eq!(charter("99.0", &opening, "U1"), None);
    }

    #[test]
    fn the_opening_ends_at_a_gap_an_agent_post_or_the_limit() {
        let late = [m("100.0", "U1", "root"), m("500.0", "U1", "much later")];
        assert!(charter("100.0", &late, "U1")
            .unwrap()
            .continuations
            .is_empty());
        let agent = [
            m("100.0", "U1", "root"),
            json!({"ts":"101.0","sender":"U1","text":"agent reply","meta":{"kind":"reply"}}),
        ];
        assert!(charter("100.0", &agent, "U1")
            .unwrap()
            .continuations
            .is_empty());
        let many: Vec<Value> = (0..6)
            .map(|i| m(&format!("{}.0", 100 + i), "U1", "x"))
            .collect();
        assert_eq!(
            charter("100.0", &many, "U1").unwrap().continuations.len(),
            MAX_CONTINUATIONS
        );
    }

    #[test]
    fn a_long_charter_loses_continuations_before_the_root() {
        let root = "r".repeat(5000);
        let opening = [
            m("100.0", "U1", &root),
            m("101.0", "U1", &"a".repeat(7000)),
            m("102.0", "U1", &"b".repeat(7000)),
        ];
        let c = charter("100.0", &opening, "U1")
            .unwrap()
            .bounded(CHARTER_CAP);
        assert!(c.truncated);
        assert!(c.chars() <= CHARTER_CAP);
        assert_eq!(c.text, root, "the root stays whole");
        assert_eq!(c.continuations.len(), 1);
        let huge = charter("100.0", &[m("100.0", "U1", &"r".repeat(30000))], "U1")
            .unwrap()
            .bounded(CHARTER_CAP);
        assert!(huge.chars() <= CHARTER_CAP && huge.text.contains("charter cut"));
    }

    #[test]
    fn operations_are_cleaned_and_bounded() {
        let ops = Ops {
            upsert: vec![
                Entry {
                    key: " jira_tracking ".into(),
                    text: "Track in Jira".into(),
                    ..Entry::default()
                },
                Entry {
                    key: "bad key!".into(),
                    text: "x".into(),
                    ..Entry::default()
                },
                Entry {
                    key: "ruling:1".into(),
                    text: "y".repeat(2000),
                    kind: EntryKind::Ruling,
                    ..Entry::default()
                },
            ],
            retire: vec!["jira_tracking".into(), "old".into()],
        };
        let (ops, errors) = ops.validated();
        assert_eq!(errors.len(), 1);
        assert_eq!(ops.upsert[0].key, "jira_tracking");
        assert_eq!(ops.upsert[1].text.chars().count(), ENTRY_TEXT_CAP);
        assert_eq!(
            ops.retire,
            vec!["old"],
            "an upserted key is not also retired"
        );
    }

    #[test]
    fn open_entries_are_pinned_before_done_ones() {
        let e = |key: &str, status, updated| Stored {
            entry: Entry {
                key: key.into(),
                text: "t".repeat(300),
                status,
                ..Entry::default()
            },
            revision: 1,
            actor: "parent".into(),
            updated,
        };
        let entries = [
            e("done-old", EntryStatus::Done, 1.),
            e("open", EntryStatus::Open, 2.),
            e("done-new", EntryStatus::Done, 3.),
        ];
        let (kept, left) = bounded_ledger(&entries, 800);
        let keys: Vec<_> = kept.iter().map(|e| e.entry.key.as_str()).collect();
        assert_eq!(keys, ["open", "done-new"]);
        assert_eq!(left, 1);
    }
}
