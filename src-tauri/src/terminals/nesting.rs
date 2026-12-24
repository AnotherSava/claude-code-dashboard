//! Nesting a worker's tab under its parent's tab, on a terminal whose sidebar
//! groups sessions (agterm's companions).
//!
//! A row whose session runs in a git worktree works for the row of that
//! repository's main checkout (`AgentSession::worker_of`), and the widget draws
//! it under that row. This does the same in the terminal: a worker's tab, local
//! or a `⇄` tab rendering the other machine's worker, is moved under its
//! parent's tab, so the two read as one piece of work there too.
//!
//! The rule, per target its row claims through `labels::join`:
//!
//! 1. The row is a worker, its parent row's tab is claimed too and top-level,
//!    and the worker's tab is top-level with no companions of its own: nest it
//!    under the parent's tab.
//! 2. The tab is one this process nested, and the tab it nested it under no
//!    longer carries one of this dashboard's titles, as when the parent's
//!    agent exited and left a shell, or the `⇄` attach ended: make it
//!    top-level again, so a worker that is still running is not left under a
//!    tab that belongs to nothing.
//! 3. Anything else is left where it is, a placement the user made included.
//!
//! A tab whose parent title is ours but names no row, as through a `/clear`'s
//! gap between its end and its start, is left nested, since the row comes back.
//! A parent tab whose agent has exited reads as not ours whatever title it
//! still shows (`LabelTarget::join_title`).
//! A move the terminal refuses (a parent in another window, a group agterm
//! cannot take) is not asked again for the same pair while this process runs.
//!
//! Runs inside `labels`' worker after the tints, on the targets that pass read.

use std::collections::{HashMap, HashSet};

use super::labels::{join, Claim, Declined, DesiredLabel};
use super::{LabelTarget, TerminalAdapter};

/// One move the plan calls for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NestMove {
    pub key: String,
    /// The parent's key, or `None` to make the tab top-level again.
    pub parent: Option<String>,
    /// The row the moved tab is joined to, where one is.
    pub row: Option<String>,
}

/// The moves that bring every target in line with the module doc's rule.
/// Pure. `nested` maps each key this process nested to the parent key it
/// nested it under; `refused` holds the `(key, parent)` pairs the terminal
/// refused.
pub fn plan(rows: &[DesiredLabel], targets: &[LabelTarget], nested: &HashMap<String, String>, refused: &HashSet<(String, Option<String>)>) -> Vec<NestMove> {
    let titles: Vec<Option<&str>> = targets.iter().map(LabelTarget::join_title).collect();
    let mut declined: Vec<Declined> = Vec::new();
    let claims = join(rows, &titles, &mut declined);
    let tab_of: HashMap<&str, &LabelTarget> = targets.iter().zip(&claims).filter_map(|(t, c)| match c {
        Claim::Row(r) => Some((r.row.as_str(), t)),
        _ => None,
    }).collect();
    let has_companions = |key: &str| targets.iter().any(|t| t.parent.as_deref() == Some(key));
    let mut out = Vec::new();
    for (t, claim) in targets.iter().zip(&claims) {
        let row = match claim {
            Claim::Row(r) => Some(*r),
            _ => None,
        };
        let parent_tab = row.and_then(|r| r.worker_of.as_deref()).and_then(|p| tab_of.get(p)).filter(|p| p.key != t.key && p.parent.is_none());
        let want = match (parent_tab, &t.parent) {
            (Some(p), None) if !has_companions(&t.key) => Some(Some(p.key.clone())),
            (_, Some(current)) if nested.get(&t.key) == Some(current) && parent_left(current, targets, &claims) => Some(None),
            _ => None,
        };
        if let Some(parent) = want {
            if !refused.contains(&(t.key.clone(), parent.clone())) {
                out.push(NestMove { key: t.key.clone(), parent, row: row.map(|r| r.row.clone()) });
            }
        }
    }
    out
}

/// Whether the tab at `key` no longer carries one of this dashboard's titles.
/// A tab no longer listed is gone, and its companions went with it.
fn parent_left(key: &str, targets: &[LabelTarget], claims: &[Claim]) -> bool {
    targets.iter().zip(claims).find(|(t, _)| t.key == key).is_some_and(|(_, c)| matches!(c, Claim::Foreign))
}

/// Whether the nesting half of a pass moved, found nothing to do, or had a
/// move refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    Unchanged,
    MoveRefused,
}

impl Outcome {
    pub fn slug(self) -> &'static str {
        match self {
            Outcome::Applied => "applied",
            Outcome::Unchanged => "unchanged",
            Outcome::MoveRefused => "move_refused",
        }
    }
}

/// Plan against `targets` and make the moves, keeping `nested` and `refused`
/// current. A refused move does not stop the others, each pair being refused
/// for reasons of its own.
pub fn pass(adapter: &dyn TerminalAdapter, rows: &[DesiredLabel], targets: &[LabelTarget], nested: &mut HashMap<String, String>, refused: &mut HashSet<(String, Option<String>)>) -> Outcome {
    let mut outcome = Outcome::Unchanged;
    for m in plan(rows, targets, nested, refused) {
        let row = m.row.as_deref().unwrap_or("");
        let parent = m.parent.as_deref().unwrap_or("");
        match adapter.nest_session(&m.key, m.parent.as_deref()) {
            Ok(()) => {
                tracing::info!(decision = "nest_write", chat_id = %row, key = %m.key, parent, ok = true, "terminal session nested");
                match &m.parent {
                    Some(p) => {
                        nested.insert(m.key.clone(), p.clone());
                    }
                    None => {
                        nested.remove(&m.key);
                    }
                }
                if outcome == Outcome::Unchanged {
                    outcome = Outcome::Applied;
                }
            }
            Err(error) => {
                tracing::warn!(decision = "nest_write", chat_id = %row, key = %m.key, parent, ok = false, error = %error, "terminal session nest refused");
                refused.insert((m.key, m.parent));
                outcome = Outcome::MoveRefused;
            }
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminals::{LabelBudget, TintSurfaces};

    fn row(id: &str, worker_of: Option<&str>) -> DesiredLabel {
        DesiredLabel { row: id.into(), label: id.into(), context: None, remote: false, model: None, worker_of: worker_of.map(Into::into) }
    }

    fn target(key: &str, title: &str, parent: Option<&str>) -> LabelTarget {
        LabelTarget { key: key.into(), title: Some(title.into()), context: None, budget: LabelBudget::Utf8Bytes(256), tint: None, tint_surfaces: TintSurfaces::IconAndName, attached_remote: false, parent: parent.map(Into::into), agent_gone: false }
    }

    fn moves(m: &[NestMove]) -> Vec<(&str, Option<&str>)> {
        m.iter().map(|m| (m.key.as_str(), m.parent.as_deref())).collect()
    }

    #[test]
    fn a_workers_tab_nests_under_its_parents_tab() {
        let rows = [row("web", None), row("web-fix", Some("web"))];
        let targets = [target("W/P", "🔵 web", None), target("W/C", "✋ web-fix", None)];
        assert_eq!(moves(&plan(&rows, &targets, &HashMap::new(), &HashSet::new())), [("W/C", Some("W/P"))]);
        let done = [target("W/P", "🔵 web", None), target("W/C", "✋ web-fix", Some("W/P"))];
        assert!(plan(&rows, &done, &HashMap::new(), &HashSet::new()).is_empty(), "already nested");
    }

    #[test]
    fn nothing_moves_without_both_tabs_or_under_a_companion() {
        let rows = [row("web", None), row("web-fix", Some("web"))];
        assert!(plan(&rows, &[target("W/C", "✋ web-fix", None)], &HashMap::new(), &HashSet::new()).is_empty(), "no parent tab");
        let under_companion = [target("W/X", "🟢 other", None), target("W/P", "🔵 web", Some("W/X")), target("W/C", "✋ web-fix", None)];
        assert!(plan(&rows, &under_companion, &HashMap::new(), &HashSet::new()).is_empty(), "agterm has no companion of a companion");
        let has_own = [target("W/P", "🔵 web", None), target("W/C", "✋ web-fix", None), target("W/D", "zsh", Some("W/C"))];
        assert!(plan(&rows, &has_own, &HashMap::new(), &HashSet::new()).is_empty(), "a tab with companions would bring them along");
    }

    #[test]
    fn a_user_placement_is_left_alone() {
        let rows = [row("web", None), row("web-fix", Some("web"))];
        let targets = [target("W/P", "🔵 web", None), target("W/X", "zsh", None), target("W/C", "✋ web-fix", Some("W/X"))];
        assert!(plan(&rows, &targets, &HashMap::new(), &HashSet::new()).is_empty());
    }

    #[test]
    fn a_tab_this_process_nested_goes_top_level_when_its_parent_tab_is_no_longer_ours() {
        let rows = [row("web-fix", Some("web"))];
        let nested = HashMap::from([("W/C".to_string(), "W/P".to_string())]);
        let shell = [target("W/P", "zsh", None), target("W/C", "✋ web-fix", Some("W/P"))];
        assert_eq!(moves(&plan(&rows, &shell, &nested, &HashSet::new())), [("W/C", None)]);
        let clear_gap = [target("W/P", "🟢 web", None), target("W/C", "✋ web-fix", Some("W/P"))];
        assert!(plan(&rows, &clear_gap, &nested, &HashSet::new()).is_empty(), "our title naming no row is a /clear's gap");
        assert!(plan(&rows, &shell, &HashMap::new(), &HashSet::new()).is_empty(), "nor is a tab this process did not nest moved");
    }

    #[test]
    fn a_parent_tab_whose_agent_exited_is_no_longer_ours_whatever_its_title() {
        let rows = [row("web-fix", Some("web"))];
        let nested = HashMap::from([("W/C".to_string(), "W/P".to_string())]);
        let exited = LabelTarget { agent_gone: true, ..target("W/P", "⚫ web", None) };
        let targets = [exited, target("W/C", "✋ web-fix", Some("W/P"))];
        assert_eq!(moves(&plan(&rows, &targets, &nested, &HashSet::new())), [("W/C", None)], "a tab no blank reached keeps its exited agent's last title");
    }

    #[test]
    fn a_refused_move_is_not_asked_again() {
        let rows = [row("web", None), row("web-fix", Some("web"))];
        let targets = [target("W/P", "🔵 web", None), target("V/C", "✋ web-fix", None)];
        let refused = HashSet::from([("V/C".to_string(), Some("W/P".to_string()))]);
        assert!(plan(&rows, &targets, &HashMap::new(), &refused).is_empty());
    }

    #[test]
    fn a_remote_workers_tab_nests_under_its_remote_parents_tab() {
        let synced = |id: &str, worker_of: Option<&str>| DesiredLabel { row: format!("AIR/{id}"), remote: true, worker_of: worker_of.map(|p| format!("AIR/{p}")), ..row(id, None) };
        let rows = [synced("web", None), synced("web-fix", Some("web"))];
        let targets = [target("W/P", "⇄ 🔵 web", None), target("W/C", "⇄ ✋ web-fix", None)];
        assert_eq!(moves(&plan(&rows, &targets, &HashMap::new(), &HashSet::new())), [("W/C", Some("W/P"))]);
    }
}
