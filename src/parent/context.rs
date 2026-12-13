//! Frozen text-budget rules: retain newest history, then spend the remaining
//! attachment budget on the trigger and newest history first. Mark every cut.
use crate::memory::Pinned;
use serde_json::{json, Value};
pub fn bounded(items: &[Value], budget: usize) -> Vec<Value> {
    let mut kept = Vec::new();
    let mut used = 0usize;
    for item in items.iter().rev() {
        let size = item["text"]
            .as_str()
            .map_or(0, |s| s.chars().count())
            .saturating_add(80);
        if used.saturating_add(size) > budget && !kept.is_empty() {
            break;
        }
        used = used.saturating_add(size);
        kept.push(item.clone());
    }
    kept.reverse();
    kept
}
fn comma(n: usize) -> String {
    let text = n.to_string();
    let mut result = String::new();
    for (i, c) in text.chars().enumerate() {
        if i > 0 && (text.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(c);
    }
    result
}
fn marker(kept: usize, total: usize) -> String {
    format!(
        "\n[… truncated to fit the context budget: first {} of {} characters]",
        comma(kept),
        comma(total)
    )
}
pub fn fit_attachments(views: &mut [Value], mut remaining: usize) -> usize {
    for view in views {
        let Some(text) = view["text"].as_str() else {
            continue;
        };
        let total = text.chars().count();
        if total <= remaining {
            remaining -= total;
            continue;
        }
        let initial = marker(remaining, total).chars().count();
        let tentative = remaining as i128 - initial as i128;
        let adjusted = marker(tentative.max(0) as usize, total).chars().count();
        let kept = (tentative - (adjusted as i128 - initial as i128)).max(0) as usize;
        if kept == 0 || remaining == 0 || remaining < adjusted {
            if let Some(object) = view.as_object_mut() {
                object.remove("text");
                object.insert(
                    "note".into(),
                    json!("not included: over the context budget (context_chars)"),
                );
            }
        } else {
            view["text"] = json!(format!(
                "{}{}",
                text.chars().take(kept).collect::<String>(),
                marker(kept, total)
            ));
            view["truncated"] = json!(true);
        }
        remaining = 0;
    }
    remaining
}
pub fn prepare(history: &[Value], trigger: &Value, budget: usize) -> (Vec<Value>, Value) {
    let mut history = bounded(history, budget / 2);
    let mut trigger = trigger.clone();
    let used: usize = history
        .iter()
        .map(|m| m["text"].as_str().map_or(0, |s| s.chars().count()) + 80)
        .sum();
    let mut remaining = budget.saturating_sub(used);
    if let Some(attachments) = trigger
        .get_mut("message")
        .and_then(|message| message.get_mut("attachments"))
        .and_then(Value::as_array_mut)
    {
        remaining = fit_attachments(attachments, remaining);
    }
    for item in history.iter_mut().rev() {
        if let Some(attachments) = item.get_mut("attachments").and_then(Value::as_array_mut) {
            remaining = fit_attachments(attachments, remaining);
        }
    }
    (history, trigger)
}

/// [`prepare`] with the thread's pinned memory (`session.memory`) placed
/// first: the charter within a third of `budget` and the ledger within a
/// sixth (at most [`crate::memory::CHARTER_CAP`] and
/// [`crate::memory::LEDGER_CAP`]), the charter's own messages left out of the
/// history, and what remains split between history and attachments as
/// [`prepare`] does. Returns the history, the trigger and the bounded memory.
pub fn prepare_pinned(
    history: &[Value],
    trigger: &Value,
    budget: usize,
    memory: Pinned,
) -> (Vec<Value>, Value, Pinned) {
    let memory = memory.fit(budget / 3, budget / 6);
    let history = memory.dedupe(history);
    let rest = budget.saturating_sub(memory.chars()).max(budget / 2);
    let (history, trigger) = prepare(&history, trigger, rest);
    (history, trigger, memory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{charter, Pinned};

    /// The shape of the output-formats thread (fridica, 2026-12-09): a
    /// 4,000-character root and two spec posts, then 22 replies.
    #[test]
    fn the_root_survives_a_busy_thread() {
        let mut history = vec![
            json!({"ts":"100.0","sender":"U1","text":"R".repeat(4000),"meta":null}),
            json!({"ts":"101.0","sender":"U1","text":"C".repeat(1500),"meta":null}),
            json!({"ts":"102.0","sender":"U1","text":"M".repeat(1500),"meta":null}),
        ];
        for i in 0..22 {
            history.push(json!({"ts":format!("{}.0", 200 + i),"sender":"U2","text":"a".repeat(1200),"meta":null}));
        }
        let (old, _) = prepare(&history, &json!({}), 24000);
        assert!(
            old.iter().all(|m| m["ts"] != "100.0"),
            "without pinning the root is lost"
        );

        let pinned = Pinned::build(charter("100.0", &history, "U1"), &[]);
        let (kept, _, memory) = prepare_pinned(&history, &json!({}), 24000, pinned);
        let c = memory.charter.as_ref().unwrap();
        assert_eq!(c.text.len(), 4000);
        assert!(c.author_is_owner);
        assert_eq!(c.continuations.len(), 2);
        assert!(kept
            .iter()
            .all(|m| !["100.0", "101.0", "102.0"].contains(&m["ts"].as_str().unwrap())));
        assert_eq!(
            kept.last().unwrap()["ts"],
            "221.0",
            "the newest reply is kept"
        );
        let used = memory.chars()
            + kept
                .iter()
                .map(|m| m["text"].as_str().unwrap().len() + 80)
                .sum::<usize>();
        assert!(used <= 24000, "{used}");
    }

    /// The real sizes of the output-formats charter (root 3,989 characters,
    /// spec posts 4,426 and 2,798) fit whole at the default budgets.
    #[test]
    fn a_real_campaign_charter_fits_whole_at_the_defaults() {
        let opening = [
            json!({"ts":"100.0","sender":"U1","text":"R".repeat(3989),"meta":null}),
            json!({"ts":"101.0","sender":"U1","text":"C".repeat(4426),"meta":null}),
            json!({"ts":"102.0","sender":"U1","text":"M".repeat(2798),"meta":null}),
        ];
        let pinned = Pinned::build(charter("100.0", &opening, "U1"), &[]);
        let parent = crate::config::Parent::default().context_chars;
        let (_, _, memory) = prepare_pinned(&opening, &json!({}), parent, pinned.clone());
        let c = memory.charter.unwrap();
        assert!(!c.truncated, "parent budget {parent}");
        assert_eq!(c.continuations.len(), 2);
        let worker = crate::config::Limits::default().worker_context_chars;
        let c = pinned.fit(worker / 2, worker / 5).charter.unwrap();
        assert!(!c.truncated, "worker budget {worker}");
    }

    #[test]
    fn a_small_budget_still_bounds_the_memory() {
        let history = [json!({"ts":"1.0","sender":"U1","text":"R".repeat(9000),"meta":null})];
        let pinned = Pinned::build(charter("1.0", &history, "U1"), &[]);
        let (_, _, memory) = prepare_pinned(&history, &json!({}), 3000, pinned);
        assert!(memory.chars() <= 1000);
    }
}
