//! agterm's `session context` protocol, the `session info` line that names a
//! session's dev servers, and the `session close` argv with the rule that
//! refuses a close ([`close_refusal`]), as pure functions.
//!
//! The mirror of [`super::agwinterm_wire`], and gated the same way — compiled on
//! macOS and in a test build everywhere — so the argv building, the projection
//! and the version rule are exercised by the Windows CI leg too, where the
//! adapter that calls them does not exist.
//!
//! Measured against agterm 0.34.0 (commit fe1948b9) rather than read off the
//! source, because three details of it are not derivable from the Swift:
//!
//! * **The `--` terminator must come after every option.** A context beginning
//!   with `-` is otherwise parsed as an unknown flag and the command fails with
//!   `provide exactly one of a TEXT or --clear`. `session context -- "-x"
//!   --target T` does not fix it either — everything after `--` becomes
//!   positional, so `--target` is then reported as an unexpected argument. Only
//!   options-then-`--`-then-text works, which is why [`context_argv`] builds the
//!   text last and the ordering is pinned by a test.
//! * **The budget is 256 UTF-8 bytes and is enforced**, not advisory: an
//!   over-long value is refused with `context must be at most 256 UTF-8 bytes`
//!   and the previous context stays. See [`CONTEXT_MAX_UTF8`].
//! * **An empty text is a refusal, never a clear** (`context must not be empty
//!   (use --clear to remove it)`), so [`LabelWrite::ClearContext`] maps to
//!   `--clear` and never to `""`.

#![cfg(any(target_os = "macos", test))]

use super::{LabelBudget, LabelTarget, Tint, TintOn, TintSurfaces};
use crate::workspace_memory::LastWorkspace;

/// The longest context agterm accepts, in UTF-8 bytes (`Session.contextByteLimit`).
///
/// Enforced on the *trimmed* value, which is what makes
/// [`super::labels::fit_utf8`]'s `trim_end` necessary rather than tidy: agterm
/// stores the trimmed string, so a value whose cut left a trailing space would
/// never equal its own read-back and would be rewritten on every pass.
pub(crate) const CONTEXT_MAX_UTF8: usize = 256;

/// The first agterm release with a `session context` verb.
///
/// 0.25.0 — which this machine ran until the upgrade — has no such verb at all,
/// and answers `unexpected arguments: 'context'`. `can_label` gates on this
/// rather than probing the verb, so the refusal never reaches a log line.
pub(crate) const CONTEXT_SINCE: (u32, u32, u32) = (0, 26, 0);

/// The first agterm release with `session tint`, 0.39.0.
pub(crate) const TINT_SINCE: (u32, u32, u32) = (0, 39, 0);

/// The first agterm release that moves a top-level session under another as
/// its companion (`session move --parent`), 0.44.0. 0.43.0 moved only a
/// companion between parents.
pub(crate) const NEST_SINCE: (u32, u32, u32) = (0, 44, 0);

/// The `version --json` answer's app version, or `None` when the shape is not
/// what this knows.
pub(crate) fn app_version(value: &serde_json::Value) -> Option<&str> {
    value.get("result")?.get("app")?.get("version")?.as_str()
}

/// Whether `version` is at least [`CONTEXT_SINCE`].
///
/// A plain major/minor/patch compare, lenient about anything after the patch (a
/// `-rc1` or a build suffix) and refusing anything it cannot parse — an
/// unreadable version is treated as too old, so the feature stays off rather
/// than writing into a terminal that may not understand it.
pub(crate) fn supports_context(version: &str) -> bool {
    at_least(version, CONTEXT_SINCE)
}

/// Whether `version` is at least [`TINT_SINCE`], by [`supports_context`]'s rule.
pub(crate) fn supports_tint(version: &str) -> bool {
    at_least(version, TINT_SINCE)
}

/// Whether `version` is at least [`NEST_SINCE`], by [`supports_context`]'s rule.
pub(crate) fn supports_nesting(version: &str) -> bool {
    at_least(version, NEST_SINCE)
}

fn at_least(version: &str, since: (u32, u32, u32)) -> bool {
    let mut parts = version.split(['.', '-', '+']).map(str::parse::<u32>);
    let (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch))) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    (major, minor, patch) >= since
}

/// Every labellable session in one window's `tree --json`, as [`LabelTarget`]s.
///
/// The key is `<window>/<session>`. agterm resolves a session id across windows
/// on a write, so `--window` is not needed to address one — but a read is
/// per-window (a bare `tree` projects only the frontmost), so the window is
/// already in hand and carrying it costs nothing and keeps the key unique
/// without assuming anything about agterm's id space.
///
/// `context` is the tree's **shown** value. On a session attached from another
/// Mac that is the local override else the origin's mirrored context, so it can
/// be a value this dashboard never wrote.
///
/// `tint` is read from the tree's `tint` and `tintOn` ([`Tint::from_node`]),
/// and `attached_remote` from what runs in the session ([`attached_name`]).
/// `parent` is the tree's `parent`, on a companion only, keyed like the
/// session's own key, since a companion shares its parent's window, and
/// `agent_gone` is [`agent_gone`] of the session's node where the tree reports
/// a `foreground` or a `foregroundShell` at all, so a tree that says neither
/// leaves every tab joinable. agterm 0.48.0 reports a tab whose agent exited
/// with no `foreground` key and `foregroundShell` set.
pub(crate) fn targets_from(window: &str, sessions: &[serde_json::Value]) -> Vec<LabelTarget> {
    sessions
        .iter()
        .filter_map(|s| {
            let id = s.get("id").and_then(serde_json::Value::as_str)?;
            Some(LabelTarget {
                key: format!("{window}/{id}"),
                title: s.get("title").and_then(serde_json::Value::as_str).map(str::to_string),
                context: s.get("context").and_then(serde_json::Value::as_str).map(str::to_string),
                budget: LabelBudget::Utf8Bytes(CONTEXT_MAX_UTF8),
                tint: Tint::from_node(s),
                tint_surfaces: TintSurfaces::IconAndName,
                attached_remote: attached_name(s).is_some(),
                parent: s.get("parent").and_then(serde_json::Value::as_str).map(|p| format!("{window}/{p}")),
                agent_gone: (s.get("foreground").is_some() || s.get("foregroundShell").is_some()) && agent_gone(s),
            })
        })
        .collect()
}

/// The window and session halves of a key [`targets_from`] minted.
///
/// agterm's ids are UUIDs, so the first `/` is unambiguous.
pub(crate) fn split_key(key: &str) -> Option<(&str, &str)> {
    key.split_once('/')
}

/// The argv that sets `text` as `session`'s context in `window`.
///
/// `--` goes last, immediately before the text, for the reason the module doc
/// gives. Every element is owned because the text is.
pub(crate) fn context_argv(window: &str, session: &str, text: &str) -> Vec<String> {
    vec![
        "session".into(),
        "context".into(),
        "--target".into(),
        session.into(),
        "--window".into(),
        window.into(),
        "--json".into(),
        "--".into(),
        text.into(),
    ]
}

/// The argv that clears `session`'s context in `window`.
pub(crate) fn clear_argv(window: &str, session: &str) -> Vec<String> {
    vec!["session".into(), "context".into(), "--clear".into(), "--target".into(), session.into(), "--window".into(), window.into(), "--json".into()]
}

/// The argv that closes `session` in `window`, ending whatever runs in it.
pub(crate) fn close_argv(window: &str, session: &str) -> Vec<String> {
    vec!["session".into(), "close".into(), "--target".into(), session.into(), "--window".into(), window.into(), "--json".into()]
}

/// The argv that prints the visible screen of `session`'s primary pane in
/// `window` as plain text, for reading the composer back. The primary pane,
/// because it is the one [`close_refusal`] and [`typing_refusal`] judge.
pub(crate) fn text_argv(window: &str, session: &str) -> Vec<String> {
    vec!["session".into(), "text".into(), "--pane".into(), "primary".into(), "--target".into(), session.into(), "--window".into(), window.into(), "--json".into()]
}

/// The argv that types `text` into `session`'s primary pane in `window`. `--`
/// goes last, immediately before the text, as in [`context_argv`]; measured on
/// 0.40.0 to serve this verb the same way. Enter is the text `"\r"`.
pub(crate) fn type_argv(window: &str, session: &str, text: &str) -> Vec<String> {
    vec![
        "session".into(),
        "type".into(),
        "--pane".into(),
        "primary".into(),
        "--target".into(),
        session.into(),
        "--window".into(),
        window.into(),
        "--json".into(),
        "--".into(),
        text.into(),
    ]
}

/// What the composer holds in a [`text_argv`] answer, `None` when no composer
/// is on screen or the answer carries no text.
///
/// agterm's text is plain, so a faint placeholder in an empty composer would
/// read as a draft and refuse the typing; measured on 0.40.0, a finished
/// session's composer shows none, and refusing is the safe direction.
pub(crate) fn composer_text(answer: &serde_json::Value) -> Option<String> {
    let text = answer.get("result")?.get("text")?.as_str()?;
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    super::composer::composer_in(&lines)
}

/// Why keys must not be typed into this session, or `None` when they may.
/// `node` is the session's `tree --json` node and `front` whether its window
/// is agterm's active one with agterm in front.
///
/// The session selected in the window in front may have someone reading or
/// typing in it, and an unknown front counts as in front, since a refusal
/// costs a retry while keys in a person's face cost their typing. An overlay
/// over the session would take the keys, and the primary pane must still run
/// the agent, for the reason [`close_refusal`] gives.
pub(crate) fn typing_refusal(node: &serde_json::Value, front: super::Front) -> Option<String> {
    let selected = node.get("active").and_then(serde_json::Value::as_bool) == Some(true);
    if selected && front != super::Front::No {
        return Some("the session is the one selected in agterm's window in front, so someone may be using it".to_string());
    }
    if super::agterm_facts::cover(Some(node)) != super::Cover::Clear {
        return Some("an overlay covers the session, so it would take the keys".to_string());
    }
    close_refusal(node)
}

/// The OSC 0 text that puts `title` on an agterm tab. A blank goes out as one
/// space: agterm 0.48.0 keeps the old title through an empty OSC 0 but takes a
/// space, and the sidebar then names the tab by its cwd, as a cleared title
/// used to. A space reads as no title of ours to `terminal_title::parse_title`.
pub(crate) fn title_to_write(title: &str) -> &str {
    if title.is_empty() { " " } else { title }
}

/// Whether the agent has gone from the session after `/exit`: its primary pane
/// is back at a bare shell, which a session the dashboard started `exec`s and
/// a hand-started one returns to, or runs nothing at all, which is how
/// `tree` reports a pane whose command was `claude` itself once it exits
/// (`foreground: null`, observed on 0.40.0). Another program in front is not
/// the agent's leftovers, so it is not closed.
pub(crate) fn agent_gone(node: &serde_json::Value) -> bool {
    matches!(super::agterm_facts::occupant(Some(node)), super::Occupant::Shell | super::Occupant::Unknown("no_foreground"))
}

/// What [`servers_line`] starts with, so the line begins under the session's
/// name rather than under the status glyph before it. agterm offers no indent,
/// so the offset is made of characters: three figure spaces (U+2007) measured
/// on 0.40.0 to put the `▶` on the name's first pixel, where ordinary or
/// no-break spaces fall short and two em spaces overshoot.
const SERVERS_INDENT: &str = "\u{2007}\u{2007}\u{2007}";

/// [`SERVERS_INDENT`] for a title that carries the remote badge, whose `⇄ `
/// moves the name 31 px further right at 2×. Five figure spaces and a hair
/// space (U+200A), measured on 0.40.0 to put the `▶` 1 px short of the name;
/// a second hair space or a thin space overshoots by 1 px.
const BADGED_SERVERS_INDENT: &str = "\u{2007}\u{2007}\u{2007}\u{2007}\u{2007}\u{200A}";

/// What stands between two entries of [`servers_line`], the line's only mark
/// besides the dev server's `▶`: a coloured bullet, so the entries read apart
/// at a glance. agterm's info markup takes only its named palette
/// (`TintColor`), no hex.
const SERVERS_SEPARATOR: &str = " ^[•](color: \"teal\") ";

/// The info line naming a session's running dev servers, a green `▶` then
/// `dev server`, and the other processes it started that outlive it, each
/// label once, either part left out where it has nothing. Neither
/// ports nor pids are shown; `GET /api/dev-server` gives the chord its port.
/// Inline markdown, so it is sent with `--markdown`; a label is limited by
/// `leftovers::verdict` to characters markdown leaves alone.
pub(crate) fn servers_line(ports: &[u16], daemons: &[String], badged: bool) -> String {
    let mut entries = Vec::new();
    if !ports.is_empty() {
        let noun = if ports.len() == 1 { "dev server" } else { "dev servers" };
        entries.push(format!("^[▶](color: \"green\") {noun}"));
    }
    let mut labels: Vec<&str> = Vec::new();
    for d in daemons {
        if !labels.contains(&d.as_str()) {
            labels.push(d);
        }
    }
    entries.extend(labels.iter().map(|label| label.to_string()));
    let indent = if badged { BADGED_SERVERS_INDENT } else { SERVERS_INDENT };
    format!("{indent}{}", entries.join(SERVERS_SEPARATOR))
}

/// The argv that sets `session`'s info line to [`servers_line`], expiring by
/// itself after `hide_after_secs` unless set again. `--` goes last, as in
/// [`context_argv`]; measured on 0.40.0 to serve this verb the same way.
///
/// No `--window`: agterm resolves a session id across windows, and the id
/// arrives from the session's own environment with no window beside it.
pub(crate) fn servers_argv(session: &str, ports: &[u16], daemons: &[String], badged: bool, hide_after_secs: u64) -> Vec<String> {
    vec![
        "session".into(),
        "info".into(),
        "--markdown".into(),
        "--hide-after".into(),
        hide_after_secs.to_string(),
        "--target".into(),
        session.into(),
        "--json".into(),
        "--".into(),
        servers_line(ports, daemons, badged),
    ]
}

/// The argv that clears `session`'s info line.
pub(crate) fn servers_clear_argv(session: &str) -> Vec<String> {
    vec!["session".into(), "info".into(), "--clear".into(), "--target".into(), session.into(), "--json".into()]
}

/// Whether agterm's refusal says the session does not exist, which is
/// knowledge that it closed rather than a failure to ask. agterm 0.40.0 answers
/// an unknown `--target` with `no such session: <id>`.
pub(crate) fn names_no_session(error: &str) -> bool {
    error.starts_with("no such session")
}

/// Why this session must not be closed, or `None` when it may. `node` is the
/// session's `tree --json` node.
///
/// The close was decided on the node's `title`, which agterm takes from the
/// session's primary pane whichever pane has focus, and a shell left in a tab
/// keeps its exited agent's title, so that pane — `foreground` — must still be
/// running the agent. Everything else in the session — the other pane of a
/// split, a scratch terminal, an overlay — ends with it on purpose: closing
/// exists to free what an abandoned session holds, and a dev server left beside
/// it is the largest part of that.
pub(crate) fn close_refusal(node: &serde_json::Value) -> Option<String> {
    (super::agterm_facts::occupant(Some(node)) != super::Occupant::Agent).then(|| "the pane the title belongs to is no longer running the agent".to_string())
}

/// Why `session` must not be closed because sessions are nested under it, or
/// `None` when none is. `tree` is its window's `tree --json` answer. A plain
/// `session close` ends a parent's companions with it, and a companion is
/// usually a worktree worker [`crate::terminals::nesting`] nested there, whose
/// agent may be mid-turn whatever the parent's row says.
pub(crate) fn companions_refusal(tree: &serde_json::Value, session: &str) -> Option<String> {
    let companions = crate::agterm::session_nodes(tree).filter(|s| s.get("parent").and_then(serde_json::Value::as_str) == Some(session)).count();
    (companions > 0).then(|| format!("{companions} session(s) nested under it would be closed with it"))
}

/// One agterm tab running the agent: its working directory, agterm's id for the
/// session, and the workspace it sits in.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct AgentTab {
    pub cwd: String,
    pub session: String,
    #[serde(flatten)]
    pub at: LastWorkspace,
}

/// Every session in `window`'s tree that runs the agent, for
/// [`crate::workspace_memory`] and for the local picker's
/// `GET /api/session/tabs`, which reads this rather than keeping its own agent
/// test.
///
/// The agent alone, because what is remembered is where the project's agent
/// lived: a plain shell opened in the project's directory from some other
/// workspace says nothing about that.
pub(crate) fn agent_tabs(window: &str, tree: &serde_json::Value) -> Vec<AgentTab> {
    let mut out = Vec::new();
    for ws in crate::agterm::workspace_nodes(tree) {
        let Some(id) = ws.get("id").and_then(serde_json::Value::as_str) else { continue };
        let name = ws.get("name").and_then(serde_json::Value::as_str).unwrap_or_default();
        for node in ws.get("sessions").and_then(serde_json::Value::as_array).into_iter().flatten() {
            let (Some(cwd), Some(session)) = (node.get("cwd").and_then(serde_json::Value::as_str), node.get("id").and_then(serde_json::Value::as_str)) else { continue };
            if super::agterm_facts::occupant(Some(node)) == super::Occupant::Agent {
                out.push(AgentTab { cwd: cwd.into(), session: session.into(), at: LastWorkspace { window: window.into(), workspace: id.into(), name: name.into() } });
            }
        }
    }
    out
}

/// What names the remote session inside a `⇄` tab's foreground argv: the word
/// after whichever of these the argv carries. agterm names a pane by its
/// process group leader, which for a tab the attach picker or
/// [`super::agterm`]'s `attach_hosted` opened is the claude repo's `attach.sh`,
/// while an ssh run by hand carries the session inside its remote command,
/// after `cc-session.sh`. The same rule as `remote_project` in that repo's
/// `skills/shared/remote_tab.py`, which must change with it.
const ATTACH_MARKERS: [&str; 2] = ["/attach.sh", "/cc-session.sh"];

/// The remote sessions a tab in one window's `tree --json` answer is attached
/// to, by the name [`ATTACH_MARKERS`] finds. The argv is flattened to words
/// first, so a marker and its name read alike whether they are two arguments or
/// two words of one; `attach.sh` refuses a name carrying a space, so the
/// flattening cannot split one.
pub(crate) fn attached_names(tree: &serde_json::Value) -> Vec<String> {
    crate::agterm::workspace_nodes(tree).flat_map(|ws| ws.get("sessions").and_then(serde_json::Value::as_array).into_iter().flatten()).filter_map(attached_name).collect()
}

/// The remote session one session node's tab is attached to, by the name
/// [`ATTACH_MARKERS`] finds in its foreground argv, or `None` for a tab that
/// attaches to nothing.
pub(crate) fn attached_name(node: &serde_json::Value) -> Option<String> {
    let argv = node.get("foreground").and_then(serde_json::Value::as_array).into_iter().flatten().filter_map(serde_json::Value::as_str);
    let words: Vec<&str> = argv.flat_map(str::split_whitespace).collect();
    words.windows(2).find(|w| ATTACH_MARKERS.iter().any(|m| w[0].ends_with(m))).map(|w| w[1].to_string())
}

/// The argv that sets (`Some`) or clears `session`'s row tint in `window`.
/// agterm refuses a placement beside `clear`, so a clear carries none.
pub(crate) fn tint_argv(window: &str, session: &str, tint: Option<&Tint>) -> Vec<String> {
    let mut argv: Vec<String> = vec!["session".into(), "tint".into()];
    match tint {
        Some(t) => {
            let colour = t.colour.word();
            let on = match t.on {
                TintOn::Icon => "icon",
                TintOn::Name => "name",
                TintOn::IconAndName => "icon,name",
            };
            argv.extend([colour, "--on".into(), on.into()]);
        }
        None => argv.push("clear".into()),
    }
    argv.extend(["--target".into(), session.into(), "--window".into(), window.into(), "--json".into()]);
    argv
}

/// The argv that moves the session at `key` under the session at `parent`
/// (`session move --parent`), or makes it top-level again
/// (`session move --top-level`, which places it after its former group). Both
/// are [`targets_from`] keys; agterm refuses a parent in another window, so a
/// pair in two windows is refused here without asking it.
pub(crate) fn nest_argv(key: &str, parent: Option<&str>) -> Result<Vec<String>, String> {
    let (window, session) = split_key(key).ok_or_else(|| format!("not a key this adapter minted: {key}"))?;
    let mut argv: Vec<String> = vec!["session".into(), "move".into()];
    match parent {
        Some(parent) => {
            let (parent_window, parent_session) = split_key(parent).ok_or_else(|| format!("not a key this adapter minted: {parent}"))?;
            if parent_window != window {
                return Err("the parent session is in another window".into());
            }
            argv.extend(["--parent".into(), parent_session.into()]);
        }
        None => argv.push("--top-level".into()),
    }
    argv.extend(["--target".into(), session.into(), "--window".into(), window.into(), "--json".into()]);
    Ok(argv)
}

/// Every workspace id in one window's `tree --json` answer.
pub(crate) fn workspace_ids(tree: &serde_json::Value) -> Vec<String> {
    crate::agterm::workspace_nodes(tree).filter_map(|w| w.get("id").and_then(serde_json::Value::as_str)).map(str::to_string).collect()
}

/// Where a started session goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    /// agterm's current workspace in its frontmost window: nothing is recorded,
    /// or what is recorded can be found neither by id nor by name.
    Current,
    /// The recorded workspace, still there.
    Workspace { window: String, workspace: String },
    /// A workspace of the recorded name, created if there is none. `window` is
    /// `None` when the recorded window is closed, which leaves the choice to
    /// agterm's frontmost window.
    Named { window: Option<String>, name: String },
}

/// Where a session for a project last seen at `last` should be started.
///
/// `ids` is the recorded window's workspace ids, `None` when that window is not
/// open or could not be read. The id comes first because it survives a rename;
/// the name is the fallback for a workspace since deleted, recreated under the
/// name it had. A blank name cannot be recreated (agterm refuses one).
pub(crate) fn placement(last: Option<&LastWorkspace>, window_open: bool, ids: Option<&[String]>) -> Placement {
    let Some(last) = last else { return Placement::Current };
    if ids.is_some_and(|ids| ids.contains(&last.workspace)) {
        return Placement::Workspace { window: last.window.clone(), workspace: last.workspace.clone() };
    }
    if last.name.trim().is_empty() {
        return Placement::Current;
    }
    Placement::Named { window: window_open.then(|| last.window.clone()), name: last.name.clone() }
}

/// The `session new` options [`placement`]'s answer adds.
pub(crate) fn placement_argv(placement: &Placement) -> Vec<String> {
    match placement {
        Placement::Current => Vec::new(),
        Placement::Workspace { window, workspace } => vec!["--window".into(), window.clone(), "--workspace".into(), workspace.clone()],
        Placement::Named { window, name } => {
            let mut argv: Vec<String> = window.iter().flat_map(|w| ["--window".to_string(), w.clone()]).collect();
            argv.extend(["--workspace-name".into(), name.clone(), "--create-workspace".into()]);
            argv
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminals::TintColour;

    fn last(name: &str) -> LastWorkspace {
        LastWorkspace { window: "W".into(), workspace: "S1".into(), name: name.into() }
    }

    #[test]
    fn a_servers_line_names_its_dev_servers_by_noun_alone() {
        assert_eq!(servers_line(&[5173], &[], false), format!("{SERVERS_INDENT}^[▶](color: \"green\") dev server"));
        assert_eq!(servers_line(&[3000, 5173], &[], false), format!("{SERVERS_INDENT}^[▶](color: \"green\") dev servers"));
    }

    #[test]
    fn the_servers_line_is_the_last_argument_after_every_option() {
        let argv = servers_argv("S", &[5173], &[], false, 45);
        let dash = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(dash, argv.len() - 2, "only the text follows `--`");
        assert_eq!(argv[argv.len() - 1], servers_line(&[5173], &[], false));
        assert_eq!(servers_line(&[3940], &[], true), format!("{BADGED_SERVERS_INDENT}^[▶](color: \"green\") dev server"));
        assert_eq!(servers_line(&[5173], &["adb".into()], false), format!("{SERVERS_INDENT}^[▶](color: \"green\") dev server{SERVERS_SEPARATOR}adb"));
        assert_eq!(servers_line(&[], &["adb".into(), "node".into(), "node".into()], false), format!("{SERVERS_INDENT}adb{SERVERS_SEPARATOR}node"), "a name repeated is shown once");
        assert!(argv[..dash].windows(2).any(|w| w == ["--hide-after", "45"]));
        assert!(argv[..dash].windows(2).any(|w| w == ["--target", "S"]));
    }

    #[test]
    fn a_clear_names_the_session_and_carries_no_text() {
        assert_eq!(servers_clear_argv("S"), ["session", "info", "--clear", "--target", "S", "--json"]);
    }

    #[test]
    fn only_an_unknown_session_reads_as_closed() {
        assert!(names_no_session("no such session: 1234"));
        assert!(!names_no_session("agtermctl timed out"));
        assert!(!names_no_session("agtermctl not found"));
    }

    #[test]
    fn nothing_recorded_starts_in_the_current_workspace() {
        assert_eq!(placement(None, true, Some(&["S1".into()])), Placement::Current);
        assert!(placement_argv(&Placement::Current).is_empty());
    }

    #[test]
    fn a_workspace_still_there_is_addressed_by_id_in_its_window() {
        let p = placement(Some(&last("web")), true, Some(&["S0".into(), "S1".into()]));
        assert_eq!(placement_argv(&p), ["--window", "W", "--workspace", "S1"]);
    }

    #[test]
    fn a_deleted_workspace_is_recreated_by_name_in_its_window() {
        let p = placement(Some(&last("web")), true, Some(&["S0".into()]));
        assert_eq!(placement_argv(&p), ["--window", "W", "--workspace-name", "web", "--create-workspace"]);
    }

    #[test]
    fn a_closed_window_leaves_the_name_to_the_frontmost_one() {
        let p = placement(Some(&last("web")), false, None);
        assert_eq!(placement_argv(&p), ["--workspace-name", "web", "--create-workspace"]);
    }

    #[test]
    fn a_blank_name_that_cannot_be_found_falls_back_to_the_current_workspace() {
        assert_eq!(placement(Some(&last("  ")), true, Some(&[])), Placement::Current);
    }

    #[test]
    fn a_tab_is_attached_to_the_session_its_attach_argv_names() {
        let tree = serde_json::json!({"ok": true, "result": {"tree": {"workspaces": [
            {"id": "S1", "name": "remote", "sessions": [
                {"id": "a", "cwd": "/", "foreground": ["/bin/sh", "/Users/u/claude/remote-session/mac/attach.sh", "games/overlay", "/tmp/token"]},
                {"id": "b", "cwd": "/", "foreground": ["ssh", "-t", "u@host", "wsl -d U -- /home/u/remote-session/wsl/cc-session.sh trips mac resume"]},
                {"id": "c", "cwd": "/p", "foreground": ["claude"]},
                {"id": "d", "cwd": "/", "foreground": ["/bin/sh", "/x/attach.sh"]},
            ]},
        ]}}});
        assert_eq!(attached_names(&tree), ["games/overlay", "trips"], "a marker with nothing after it names nothing");
    }

    #[test]
    fn only_agent_sessions_are_remembered_with_their_workspace() {
        let tree = serde_json::json!({"ok": true, "result": {"tree": {"workspaces": [
            {"id": "S1", "name": "web", "sessions": [
                {"id": "a", "cwd": "/p/agent", "foreground": ["claude"]},
                {"id": "b", "cwd": "/p/shell", "foreground": ["-zsh"]},
            ]},
            {"id": "S2", "name": "apps", "sessions": [{"id": "c", "cwd": "/p/other", "foreground": ["node", "/usr/local/bin/claude"]}]},
        ]}}});
        let seen = agent_tabs("W", &tree);
        let dirs: Vec<(&str, &str, &str)> = seen.iter().map(|t| (t.cwd.as_str(), t.session.as_str(), t.at.name.as_str())).collect();
        assert_eq!(dirs, [("/p/agent", "a", "web"), ("/p/other", "c", "apps")]);
        assert_eq!(workspace_ids(&tree), ["S1", "S2"]);
    }

    #[test]
    fn the_text_is_the_last_argument_after_a_terminator() {
        let argv = context_argv("W1", "S1", "-leading-dash task");
        assert_eq!(argv.last().unwrap(), "-leading-dash task");
        let terminator = argv.iter().position(|a| a == "--").expect("a -- terminator");
        assert_eq!(terminator, argv.len() - 2, "-- must sit immediately before the text");
        // Measured: a terminator before the options makes --target positional and
        // agtermctl reports it as an unexpected argument.
        assert!(argv.iter().position(|a| a == "--target").unwrap() < terminator);
    }

    #[test]
    fn a_clear_never_sends_an_empty_text() {
        let argv = clear_argv("W1", "S1");
        assert!(argv.iter().any(|a| a == "--clear"));
        assert!(!argv.iter().any(std::string::String::is_empty), "an empty text is refused, not a second way to clear");
        assert!(!argv.iter().any(|a| a == "--"), "nothing positional follows a clear");
    }

    #[test]
    fn a_close_names_its_session_in_its_window() {
        assert_eq!(close_argv("W1", "S1"), ["session", "close", "--target", "S1", "--window", "W1", "--json"]);
        assert_eq!(text_argv("W1", "S1"), ["session", "text", "--pane", "primary", "--target", "S1", "--window", "W1", "--json"]);
        assert_eq!(type_argv("W1", "S1", "/clear"), ["session", "type", "--pane", "primary", "--target", "S1", "--window", "W1", "--json", "--", "/clear"]);
        assert_eq!(type_argv("W1", "S1", "-x").last().map(String::as_str), Some("-x"), "text that looks like a flag stays the text, after `--`");
    }

    #[test]
    fn targets_carry_the_byte_budget_and_the_window_scoped_key() {
        let sessions = vec![
            serde_json::json!({"id": "A57195F5", "title": "🔵 agterm", "context": "fix the gate"}),
            serde_json::json!({"id": "55DD5E08", "title": "⚫ ai-dashboard"}),
        ];
        let t = targets_from("3A0E9E5A", &sessions);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].key, "3A0E9E5A/A57195F5");
        assert_eq!(t[0].context.as_deref(), Some("fix the gate"));
        assert_eq!(t[0].budget, LabelBudget::Utf8Bytes(256));
        // An unset context is absent from the node, not empty.
        assert_eq!(t[1].context, None);
        assert_eq!(split_key(&t[0].key), Some(("3A0E9E5A", "A57195F5")));
    }

    #[test]
    fn a_session_with_no_id_is_skipped_rather_than_keyed_on_nothing() {
        let sessions = vec![serde_json::json!({"title": "🔵 dash"})];
        assert!(targets_from("W1", &sessions).is_empty());
    }

    #[test]
    fn the_version_gate_is_the_release_that_shipped_the_verb() {
        assert!(!supports_context("0.25.0"), "0.25.0 has no session context verb");
        assert!(supports_context("0.26.0"));
        assert!(supports_context("0.34.0"));
        assert!(supports_context("1.0.0"));
        assert!(supports_context("0.26.0-rc1"), "a suffix after the patch is ignored");
        assert!(!supports_context("0.9"), "an unparseable version is treated as too old");
        assert!(!supports_context("unknown"));
    }

    #[test]
    fn the_app_version_is_read_off_the_version_envelope() {
        let v = serde_json::json!({"ok": true, "result": {"app": {"version": "0.34.0", "commit": "fe1948b9"}}});
        assert_eq!(app_version(&v), Some("0.34.0"));
        assert_eq!(app_version(&serde_json::json!({"ok": true, "result": {}})), None);
    }

    fn node(extra: serde_json::Value) -> serde_json::Value {
        let mut n = serde_json::json!({
            "id": "S", "hasSplit": true, "splitFocused": false, "foreground": ["claude", "--continue"],
            "surfaces": [{ "kind": "left", "paneID": "L" }, { "kind": "right", "paneID": "R" }]
        });
        for (k, v) in extra.as_object().unwrap() {
            n[k] = v.clone();
        }
        n
    }

    #[test]
    fn whatever_runs_beside_the_agent_does_not_block_a_close() {
        assert_eq!(close_refusal(&node(serde_json::json!({ "splitForeground": ["npm", "run", "dev"] }))), None);
        assert_eq!(close_refusal(&node(serde_json::json!({ "scratch": true, "overlay": true }))), None);
    }

    #[test]
    fn a_primary_pane_no_longer_running_the_agent_blocks_a_close() {
        let shell = node(serde_json::json!({ "hasSplit": false, "foreground": null, "foregroundShell": "zsh" }));
        assert_eq!(close_refusal(&shell).as_deref(), Some("the pane the title belongs to is no longer running the agent"));
        let program = node(serde_json::json!({ "hasSplit": false, "foreground": ["npm", "run", "dev"] }));
        assert_eq!(close_refusal(&program).as_deref(), Some("the pane the title belongs to is no longer running the agent"));
    }

    #[test]
    fn focus_on_the_split_pane_does_not_change_which_pane_is_judged() {
        // agterm's `title` is the primary pane's whichever pane has focus, so the
        // agent there is what the close was decided on.
        let focus_on_split = node(serde_json::json!({ "splitFocused": true, "splitForeground": ["npm", "run", "dev"] }));
        assert_eq!(close_refusal(&focus_on_split), None);
    }

    #[test]
    fn the_composer_is_read_off_the_text_answer() {
        let answer = |text: &str| serde_json::json!({"ok": true, "result": {"pane": "left", "text": text}});
        assert_eq!(composer_text(&answer("✻ Brewed for 14s\n──── tripit ──\n❯ \n──────\n\n  ⏵⏵ auto mode on")).as_deref(), Some(""));
        assert_eq!(composer_text(&answer("──────\n❯ /clear\n──────")).as_deref(), Some("/clear"));
        assert_eq!(composer_text(&answer("Do you want to proceed?\n❯ 1. Yes")), None, "a dialog in place of the composer is no composer");
        assert_eq!(composer_text(&serde_json::json!({"ok": true, "result": {}})), None);
    }

    #[test]
    fn typing_refuses_the_session_in_front_and_whatever_the_close_refuses() {
        let background = node(serde_json::json!({}));
        assert_eq!(typing_refusal(&background, crate::terminals::Front::No), None);
        assert_eq!(typing_refusal(&background, crate::terminals::Front::Yes), None, "a session not selected is typed into whatever window is in front");
        let selected = node(serde_json::json!({ "active": true }));
        assert_eq!(typing_refusal(&selected, crate::terminals::Front::No), None, "selected in a window behind another is out of sight");
        for front in [crate::terminals::Front::Yes, crate::terminals::Front::Unknown("frontmost_unreadable")] {
            assert!(typing_refusal(&selected, front).unwrap().contains("selected in agterm's window in front"), "{front:?}");
        }
        let covered = node(serde_json::json!({ "overlay": true }));
        assert!(typing_refusal(&covered, crate::terminals::Front::No).unwrap().contains("overlay"));
        let shell = node(serde_json::json!({ "hasSplit": false, "foreground": null, "foregroundShell": "zsh" }));
        assert_eq!(typing_refusal(&shell, crate::terminals::Front::No), close_refusal(&shell));
    }
    #[test]
    fn a_blank_title_goes_out_as_a_space_and_any_other_unchanged() {
        assert_eq!(title_to_write(""), " ", "agterm ignores an empty OSC 0");
        assert_eq!(title_to_write("⚫ web"), "⚫ web");
        assert!(crate::terminal_title::parse_title(title_to_write("")).is_none(), "the blank names no row");
    }
    #[test]
    fn a_bare_shell_or_an_exited_pane_reads_as_the_agent_gone() {
        assert!(!agent_gone(&node(serde_json::json!({}))), "the agent still running");
        assert!(agent_gone(&node(serde_json::json!({ "foreground": ["-zsh", "-i"] }))));
        assert!(agent_gone(&node(serde_json::json!({ "foreground": null }))), "a pane whose command was claude exits with it");
        assert!(agent_gone(&node(serde_json::json!({ "foreground": [] }))));
        assert!(!agent_gone(&node(serde_json::json!({ "foreground": ["npm", "run", "dev"] }))), "another program is not the agent's leftovers");
    }

    /// The tree's shape as agterm 0.40.0 printed it on the Mac for an attach.sh tab.
    #[test]
    fn a_target_reads_its_tint_and_whether_it_is_an_attach_tab() {
        let attach = serde_json::json!({ "id": "S1", "title": "⇄ 🟢 auth", "tint": "gray", "tintOn": ["icon", "name"], "foreground": ["/bin/sh", "/Users/u/Projects/claude/claude/remote-session/mac/attach.sh", "auth"] });
        let local = serde_json::json!({ "id": "S2", "title": "🟢 agterm", "tint": null, "tintOn": null, "foreground": ["claude", "--continue"] });
        let t = targets_from("W", &[attach, local]);
        assert_eq!((t[0].tint, t[0].attached_remote), (Some(Tint { colour: TintColour::Gray, on: TintOn::IconAndName }), true));
        assert_eq!((t[1].tint, t[1].attached_remote), (None, false));
    }

    /// A tab whose agent exited keeps its last title wherever no blank reached
    /// it, the dashboard being down when the agent exited.
    #[test]
    fn a_target_whose_agent_exited_joins_no_row() {
        let exited = serde_json::json!({ "id": "D", "title": "⚫ web", "foreground": null });
        let shell = serde_json::json!({ "id": "S", "title": "⚫ web", "foreground": ["-zsh"] });
        let live = serde_json::json!({ "id": "L", "title": "🔵 web", "foreground": ["claude"] });
        let unsaid = serde_json::json!({ "id": "U", "title": "🔵 web" });
        let shell_only = serde_json::json!({ "id": "Z", "title": "⚫ web", "foregroundShell": "zsh" });
        let t = targets_from("W", &[exited, shell, live, unsaid, shell_only]);
        assert_eq!(t.iter().map(LabelTarget::join_title).collect::<Vec<_>>(), [None, None, Some("🔵 web"), Some("🔵 web"), None]);
    }

    /// The tree reports `parent` on a companion only.
    #[test]
    fn a_target_reads_its_parent_keyed_like_its_own_key() {
        let parent = serde_json::json!({ "id": "P", "title": "🔵 web" });
        let companion = serde_json::json!({ "id": "C", "title": "⇄ 🟢 web fix", "parent": "P" });
        let t = targets_from("W", &[parent, companion]);
        assert_eq!((t[0].parent.as_deref(), t[1].parent.as_deref()), (None, Some("W/P")));
    }

    #[test]
    fn a_session_with_companions_refuses_a_close() {
        let tree = serde_json::json!({ "ok": true, "result": { "tree": { "workspaces": [{ "id": "ws", "sessions": [{ "id": "P" }, { "id": "C", "parent": "P" }] }] } } });
        assert!(companions_refusal(&tree, "P").is_some());
        assert_eq!(companions_refusal(&tree, "C"), None);
    }

    #[test]
    fn a_nest_moves_under_a_parent_in_the_same_window_and_back_to_the_top() {
        assert_eq!(nest_argv("W/C", Some("W/P")).unwrap(), ["session", "move", "--parent", "P", "--target", "C", "--window", "W", "--json"]);
        assert_eq!(nest_argv("W/C", None).unwrap(), ["session", "move", "--top-level", "--target", "C", "--window", "W", "--json"]);
        assert!(nest_argv("W/C", Some("X/P")).is_err(), "agterm keeps a companion in its parent's window");
        assert!(supports_nesting("0.44.0") && !supports_nesting("0.43.9"));
    }

    #[test]
    fn an_unknown_tint_colour_reads_as_none() {
        assert_eq!(Tint::from_node(&serde_json::json!({ "tint": "teal", "tintOn": ["name"] })), None);
        assert_eq!(Tint::from_node(&serde_json::json!({ "tint": "purple", "tintOn": [] })), None);
    }

    #[test]
    fn a_tint_argv_carries_its_placement_and_a_clear_none() {
        let purple = Tint { colour: TintColour::Purple, on: TintOn::Name };
        assert_eq!(tint_argv("W", "S", Some(&purple)), ["session", "tint", "purple", "--on", "name", "--target", "S", "--window", "W", "--json"]);
        assert_eq!(tint_argv("W", "S", None), ["session", "tint", "clear", "--target", "S", "--window", "W", "--json"]);
    }

    #[test]
    fn tint_is_served_from_0_39_0() {
        assert!(!supports_tint("0.38.9"));
        assert!(supports_tint("0.39.0"));
        assert!(supports_tint("0.40.0"));
    }
}
