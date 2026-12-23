//! agwinterm's control protocol, as pure functions.
//!
//! The pipe carries newline-delimited UTF-8 JSON, one request and one reply per
//! line. A request is `{"cmd", "target", "window", "args"}`, with `target` and
//! `window` at the top level and everything else in `args`; a reply is
//! `{"ok":true,"result":…}` or `{"ok":false,"error":"…"}`. Sessions belong to a
//! window, and both `tree` and a write's target are resolved inside the window
//! named in the request, so listing everything is `window.list` followed by one
//! `tree` per open window, and every write names its window.
//!
//! Everything here is a pure function so the parsing runs on any platform's test
//! build; `agwinterm` owns the pipe.

use serde_json::{json, Value};

use super::{LabelBudget, LabelTarget, Tint, TintSurfaces};

/// Where agwinterm listens when nothing says otherwise: a release build's pipe.
pub const DEFAULT_PIPE: &str = r"\\.\pipe\agwinterm";

/// The pipe path, from `AGWINTERM_PIPE` when it is set.
///
/// agwinterm sets that variable to the bare pipe name, while its own agent skill
/// describes it as the full path, so both forms are accepted.
pub fn pipe_path(env: Option<&str>) -> String {
    match env.map(str::trim).filter(|v| !v.is_empty()) {
        Some(full) if full.starts_with(r"\\.\pipe\") => full.to_string(),
        Some(name) => format!(r"\\.\pipe\{name}"),
        None => DEFAULT_PIPE.to_string(),
    }
}

/// `ping`, whose reply names the build: `agwinterm <version>`.
pub fn ping_req() -> String {
    json!({ "cmd": "ping" }).to_string()
}

/// `window.list`.
pub fn windows_req() -> String {
    json!({ "cmd": "window.list" }).to_string()
}

/// `tree` for one window. Without a window it would answer for the frontmost
/// one only.
pub fn tree_req(window: &str) -> String {
    json!({ "cmd": "tree", "window": window }).to_string()
}

/// `session context <text>`, addressed by window and session id. agwinterm
/// reads the text from `args.context`.
pub fn context_req(window: &str, target: &str, text: &str) -> String {
    json!({ "cmd": "session.context", "target": target, "window": window, "args": { "context": text } }).to_string()
}

/// `session tint`: colour the session's name in the sidebar, or `clear` it
/// (`None`). Only the name: agwinterm refuses `--on icon`, so the placement is
/// never sent and the tint lands on its one surface, `name`.
pub fn tint_req(window: &str, target: &str, tint: Option<&Tint>) -> String {
    let colour = tint.map_or_else(|| "clear".to_string(), |t| t.colour.word());
    json!({ "cmd": "session.tint", "target": target, "window": window, "args": { "tint": colour } }).to_string()
}

/// A request [`tint_probe_refusal`] reads to tell whether this agwinterm has
/// `session.tint` at all: a colour no build accepts, which a build with the
/// verb refuses before resolving a session, changing nothing.
pub fn tint_probe_req() -> String {
    json!({ "cmd": "session.tint", "args": { "tint": "-" } }).to_string()
}

/// Whether the refusal [`tint_probe_req`] drew means the verb exists. An
/// agwinterm without it answers `unknown command 'session.tint'`; one with it
/// refuses the colour.
pub fn tint_probe_refusal(error: &str) -> bool {
    !error.starts_with("unknown command")
}

/// `session context --clear`.
pub fn clear_context_req(window: &str, target: &str) -> String {
    json!({ "cmd": "session.context", "target": target, "window": window, "args": { "clear": true } }).to_string()
}

/// `session type`: `text` written to the pane's input as keystrokes, a `\r`
/// being Enter. agwinterm refuses any other control byte.
pub fn type_req(window: &str, target: &str, text: &str) -> String {
    json!({ "cmd": "session.type", "target": target, "window": window, "args": { "text": text } }).to_string()
}

/// `session close`: close the session's tab and everything in it.
pub fn close_req(window: &str, target: &str) -> String {
    json!({ "cmd": "session.close", "target": target, "window": window }).to_string()
}

/// `session text --styles` over the screen of `target`. The whole screen and
/// not its last rows: while a smaller client is attached through tmux, the
/// rows below tmux's window are fill, and a pane can show more of them than
/// any fixed count, which leaves the composer above the rows read.
pub fn styled_text_req(window: &str, target: &str) -> String {
    json!({ "cmd": "session.text", "target": target, "window": window, "args": { "styles": true } }).to_string()
}

/// A `session.new` request for a session running `command` with no shell
/// around it, left behind whatever is selected. It names no window, so
/// agwinterm puts it in its active workspace.
pub fn new_session_req(command: &str) -> String {
    json!({ "cmd": "session.new", "args": { "command": command, "command-mode": "direct", "no-select": true } }).to_string()
}

/// The command a tab attaching to the holder session `name` runs:
/// `cc-session.sh <name> windows start` under WSL, the call every tab opened
/// on a remote session here makes. agwinterm splits a direct command by
/// Windows argv rules and `wsl.exe -e` runs no shell, so each argument is
/// quoted by those rules ([`argv_quote`]) and arrives as exactly one argument
/// whatever it holds, a space included. The name is normally the one this
/// machine's own `cc-session.sh … detach` printed (`tmux_wire::hosted_name`),
/// but a hop receipt or `POST /api/sync/attach` can hand one over from a peer,
/// so a name `cc-session.sh` would read as an option (a leading `-`), or one
/// carrying a control character, is refused.
pub fn attach_command(script: &str, name: &str) -> Result<String, String> {
    if name.is_empty() || name.starts_with('-') || name.chars().any(char::is_control) {
        return Err(format!("refusing hosted session name {name:?}"));
    }
    Ok(format!("wsl.exe -e {} {} windows start", argv_quote(script), argv_quote(name)))
}

/// `arg` in double quotes as the Windows argv rules (`CommandLineToArgvW`)
/// read it back: a quote is escaped with a backslash, and the backslashes
/// before a quote, or before the closing one, are doubled.
fn argv_quote(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// A reply's `result`, or its `error` text.
pub fn parse_reply(line: &str) -> Result<Value, String> {
    let reply: Value = serde_json::from_str(line).map_err(|e| format!("unparseable reply: {e}"))?;
    match reply.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
        Some(false) => Err(reply.get("error").and_then(Value::as_str).unwrap_or("refused with no reason").to_string()),
        None => Err(format!("reply carries no ok field: {line}")),
    }
}

/// The ids of the open windows in a `window.list` result. A closed window
/// answers "window not found" to `tree`, so it is left out here.
pub fn parse_windows(result: &Value) -> Vec<String> {
    open_windows(result).filter_map(|w| w.get("id").and_then(Value::as_str).map(str::to_string)).collect()
}

/// The window nodes of a `window.list` result that say they are open. A window
/// with no `open` flag counts as closed, so [`parse_windows`] and
/// [`active_window`] agree about which windows exist.
fn open_windows(result: &Value) -> impl Iterator<Item = &Value> {
    result.get("windows").and_then(Value::as_array).into_iter().flatten().filter(|w| w.get("open").and_then(Value::as_bool) == Some(true))
}

/// One session from a `tree` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgSession {
    /// The session id, which a write addresses.
    pub target: String,
    /// The focused pane's program title, as [`SessionView::title`].
    pub title: Option<String>,
    /// `None` when unset.
    pub context: Option<String>,
    /// The sidebar name's tint, `None` when untinted or a colour this build
    /// does not know ([`Tint::from_node`]).
    pub tint: Option<Tint>,
}

/// Every session in a `tree` result, across its workspaces.
pub fn parse_tree(result: &Value) -> Vec<AgSession> {
    let workspaces = result.get("workspaces").and_then(Value::as_array).into_iter().flatten();
    let sessions = workspaces.flat_map(|w| w.get("sessions").and_then(Value::as_array).into_iter().flatten());
    sessions.filter_map(parse_session).collect()
}

fn parse_session(node: &Value) -> Option<AgSession> {
    let text = |key: &str| node.get(key).and_then(Value::as_str).map(str::to_string);
    Some(AgSession { target: text("id")?, title: text("title"), context: text("context"), tint: Tint::from_node(node) })
}

/// The window agwinterm says is frontmost, from a `window.list` result: the open
/// window marked `active`.
///
/// That flag is agwinterm's live `_frontmostId`, which a library window takes the
/// moment it is activated, so it is read here rather than from the `Frontmost` of
/// the window index file, which is saved through the same settling writer as the
/// window files and can lag or lose a save the same way.
pub fn active_window(result: &Value) -> Option<String> {
    open_windows(result).find(|w| w.get("active").and_then(Value::as_bool) == Some(true)).and_then(|w| w.get("id")).and_then(Value::as_str).map(str::to_string)
}

/// What a `tree` says is running in one session's panes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    /// Every pane is a shell agwinterm recognizes with no child process: a
    /// prompt, and no agent behind it.
    Bare,
    /// At least one pane is not: a child process runs in it, or its root is not
    /// a shell agwinterm recognizes, such as `wsl.exe` or an agent started
    /// directly. The tree spells both the same way.
    Occupied,
    /// The tree does not say.
    Unknown,
}

/// One session as a `tree` shows it, for naming it and for judging whether input
/// to the window went to that session's agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionView {
    /// Whether the session is the window's live selection.
    pub active: bool,
    pub shell: Shell,
    /// Whether an overlay is open over the session or one of its panes. An
    /// overlay over the selected session is drawn over its output and takes its
    /// input. The scratch cover does the same and the tree does not report it.
    pub covered: bool,
    /// The focused pane's program title, or `None` when it has none. For a pane
    /// running the agent this is the console title this dashboard writes,
    /// forwarded through whatever sits between, WSL and tmux included.
    pub title: Option<String>,
}

/// Session `id` in a `tree` result, or `None` when the tree does not list it.
///
/// The shell is read from `foregroundShells`, which agwinterm fills per pane with
/// the name of a live root shell that has no children, and `null` otherwise. The
/// title is `title`, the focused pane's program title, which agwinterm reports
/// even while a custom name hides it and leaves out when the pane has none.
pub fn view_of(result: &Value, id: &str) -> Option<SessionView> {
    let node = session_node(result, id)?;
    let shell = match node.get("foregroundShells").and_then(Value::as_array).map(Vec::as_slice) {
        None | Some([]) => Shell::Unknown,
        Some(panes) if panes.iter().all(Value::is_string) => Shell::Bare,
        Some(_) => Shell::Occupied,
    };
    let covered = covered(node);
    let title = node.get("title").and_then(Value::as_str).map(str::to_string);
    Some(SessionView { active: node.get("active").and_then(Value::as_bool) == Some(true), shell, covered, title })
}

/// Whether an overlay is open over session `node` or one of its panes.
fn covered(node: &Value) -> bool {
    node.get("overlay").and_then(Value::as_bool) == Some(true) || node.get("paneOverlays").and_then(Value::as_array).is_some_and(|o| !o.is_empty())
}

/// Session `id`'s node in a `tree` result.
pub fn session_node<'a>(result: &'a Value, id: &str) -> Option<&'a Value> {
    let workspaces = result.get("workspaces").and_then(Value::as_array).into_iter().flatten();
    let mut sessions = workspaces.flat_map(|w| w.get("sessions").and_then(Value::as_array).into_iter().flatten());
    sessions.find(|s| s.get("id").and_then(Value::as_str) == Some(id))
}

/// The pane a typed command goes into, `/exit` for a close included: the
/// session's focused pane, the one its `title` is read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pane {
    /// The pane's own id, never the session's: agwinterm resolves a session id
    /// to the pane that carries it, which in a split need not be the focused
    /// one. See [`pane_id`].
    pub id: String,
    /// The pane's place in `foregroundShells`, which is in pane order.
    pub index: usize,
}

/// The pane to type a command into, or why nothing may be typed into session
/// `node`.
///
/// Typing must reach the agent's composer: an overlay over the session takes
/// its input, a focused pane that is a bare shell is a prompt that would run
/// the text as a command, and one that has exited has no agent to type into.
/// It must not reach a person mid-sentence, so the selected session of
/// agwinterm's frontmost window is left alone. A draft in the composer is
/// checked separately, from the pane's text ([`composer_text`]), since the
/// tree does not carry it.
pub fn typing_pane(node: &Value, in_front: bool) -> Result<Pane, String> {
    if in_front && node.get("active").and_then(Value::as_bool) == Some(true) {
        return Err("the session is on screen in agwinterm's frontmost window".to_string());
    }
    if covered(node) {
        return Err("an overlay covers the session and would take the input".to_string());
    }
    let index = node.get("focusedPane").and_then(Value::as_u64).unwrap_or(0) as usize;
    if agent_gone(node, index) {
        return Err("the focused pane is a bare shell or has exited, so the agent is no longer running there".to_string());
    }
    let id = pane_id(node, index).ok_or("the tree names no focused pane")?.to_string();
    Ok(Pane { id, index })
}

/// The pane to type `/exit` into, or why session `node` must not be closed:
/// every [`typing_pane`] refusal, and two of the close's own.
///
/// A close types into the agent rather than ending a process, because on this
/// machine the agent often runs in a WSL tmux pane the tab only attaches to:
/// closing the tab detaches the client and leaves the agent running, while a
/// clean `/exit` ends the agent and lets tmux tear its session down. The title
/// it was chosen by must still say CLEAN, since the agent may have moved on
/// since the label read. And the close then ends the whole session, so a split
/// is closed only where its other pane is a bare shell or has exited:
/// agwinterm closes a session without confirming, and whatever ran beside the
/// agent would go with it.
pub fn close_pane(node: &Value, in_front: bool) -> Result<Pane, String> {
    let pane = typing_pane(node, in_front)?;
    if !node.get("title").and_then(Value::as_str).is_some_and(crate::terminal_title::shows_clean_here) {
        return Err("the session's title no longer shows it CLEAN".to_string());
    }
    let panes = node.get("paneIds").and_then(Value::as_array).map_or(1, Vec::len);
    if (0..panes).any(|i| i != pane.index && !agent_gone(node, i)) {
        return Err("another pane in the session is running something the close would end".to_string());
    }
    Ok(pane)
}

/// Whether the agent is no longer running in pane `index` of session `node`:
/// the pane has fallen back to a shell with no child process, or its process
/// has exited. The second is what a tab that ran `wsl … tmux attach` as its
/// command shows once the agent exits and tmux ends the session under it:
/// agwinterm keeps an exited single-pane session on screen, and its
/// `foregroundShells` entry then reads `null`, exactly as a live agent's does.
///
/// `exitedPanes` lists pane ids. A split names its panes in `paneIds`; an
/// unsplit session names none, and its one pane's id is the session's own only
/// while the pane it was created with survives a split closing, so there any
/// entry is that pane.
///
/// `exitedPanes` is a field of the agwinterm fork from 0.20.13.2. An older or
/// stock build reports none, so there an exited pane reads as a live agent and
/// a close waits out its deadline and fails.
pub fn agent_gone(node: &Value, index: usize) -> bool {
    let shell = node.get("foregroundShells").and_then(Value::as_array).and_then(|panes| panes.get(index)).is_some_and(Value::is_string);
    let mut exited = node.get("exitedPanes").and_then(Value::as_array).into_iter().flatten();
    let gone = match node.get("paneIds").and_then(Value::as_array) {
        Some(ids) => ids.get(index).and_then(Value::as_str).is_some_and(|id| exited.any(|e| e.as_str() == Some(id))),
        None => index == 0 && exited.next().is_some(),
    };
    shell || gone
}

/// The id of pane `index` of session `node`: its `paneIds` entry while the
/// session is split, else the one key of `paneCwds`, else the session's own id.
/// An unsplit session's pane carries the session id only while the pane it was
/// created with survives a split closing, which `paneCwds`, keyed by pane id,
/// does not depend on.
fn pane_id(node: &Value, index: usize) -> Option<&str> {
    match node.get("paneIds").and_then(Value::as_array) {
        Some(ids) => ids.get(index).and_then(Value::as_str),
        None if index == 0 => match node.get("paneCwds").and_then(Value::as_object) {
            Some(cwds) if cwds.len() == 1 => cwds.keys().next().map(String::as_str),
            _ => node.get("id").and_then(Value::as_str),
        },
        None => None,
    }
}

/// A row with the edge and fill tmux draws beyond a window smaller than the
/// client cut off. Edge and fill are cut only together: a row with no fill is
/// the window's own, its last column content, and dots with no edge before
/// them are text.
fn without_tmux_fill(row: &str) -> &str {
    row.trim_end_matches('·').strip_suffix(['│', '┘']).filter(|_| row.ends_with('·')).unwrap_or(row)
}

/// What Claude Code's composer holds, from a `session text --styles` result,
/// or `None` when no composer is on screen.
///
/// A close types `/exit` only into an empty composer, and checks again that it
/// holds exactly `/exit` before pressing Enter. Text there is a person's
/// draft, and the pane is the one place it shows whichever machine it is typed
/// from: tmux mirrors a client on the Mac into the same pane this tab draws,
/// so reading the pane covers the Mac's `⇄` tab without asking tmux anything.
///
/// Faint runs are left out, being the placeholder suggestions Claude Code
/// draws in an empty composer, not text anyone typed. tmux draws its window at
/// the size of its smallest client, edges it with `│` (`┘` at the corner) and
/// fills the rest of a larger client with `·`, so while the Mac is attached to
/// a session too, every row this tab shows of it, the rules included, ends in
/// that edge and fill; [`without_tmux_fill`] cuts both first. Where the
/// composer sits is [`super::composer::composer_in`]'s rule.
pub fn composer_text(styled: &Value) -> Option<String> {
    let rows = styled.get("rows").and_then(Value::as_array)?;
    let lines: Vec<String> = rows
        .iter()
        .map(|r| r.get("runs").and_then(Value::as_array).into_iter().flatten().filter(|run| run.get("faint").and_then(Value::as_bool) != Some(true)).filter_map(|run| run.get("text").and_then(Value::as_str)).collect::<String>())
        .map(|l| without_tmux_fill(&l).to_string())
        .collect();
    super::composer::composer_in(&lines)
}

/// The label targets for one window's sessions. The key is
/// `"{window}/{session}"`, so a write carries both halves of the address and
/// never resolves a session by its name.
pub fn targets_from(window: &str, sessions: &[AgSession]) -> Vec<LabelTarget> {
    sessions.iter().map(|s| LabelTarget { key: format!("{window}/{}", s.target), title: s.title.clone(), context: s.context.clone(), budget: LabelBudget::Utf16(CONTEXT_MAX_UTF16), tint: s.tint, tint_surfaces: TintSurfaces::NameOnly, attached_remote: false, parent: None, agent_gone: false }).collect()
}

/// The window and session halves of a key [`targets_from`] minted.
pub fn split_key(key: &str) -> Option<(&str, &str)> {
    key.split_once('/')
}

/// The longest context agwinterm accepts, in UTF-16 code units: its
/// `SessionContexts.MaxLength`, a display budget rather than a storage limit, so
/// `labels` cuts a longer line to it rather than having it refused.
pub const CONTEXT_MAX_UTF16: usize = 200;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminals::{TintColour, TintOn};

    #[test]
    fn a_session_reads_its_name_tint_and_an_unknown_colour_as_none() {
        let tree = json!({ "workspaces": [{ "sessions": [
            { "id": "a", "tint": "purple", "tintOn": "name" },
            { "id": "b", "tint": "#7f3fbf", "tintOn": "name" },
            { "id": "c" },
        ] }] });
        let s = parse_tree(&tree);
        assert_eq!(s.iter().map(|s| s.tint).collect::<Vec<_>>(), [Some(Tint { colour: TintColour::Purple, on: TintOn::Name }), None, None]);
        assert_eq!(targets_from("w", &s)[0].tint_surfaces, TintSurfaces::NameOnly);
    }

    #[test]
    fn a_tint_request_names_the_colour_and_never_a_placement() {
        let gray = Tint { colour: TintColour::Gray, on: TintOn::IconAndName };
        let set: Value = serde_json::from_str(&tint_req("w", "s", Some(&gray))).unwrap();
        assert_eq!(set, json!({ "cmd": "session.tint", "target": "s", "window": "w", "args": { "tint": "gray" } }));
        let clear: Value = serde_json::from_str(&tint_req("w", "s", None)).unwrap();
        assert_eq!(clear["args"], json!({ "tint": "clear" }));
    }

    #[test]
    fn the_tint_probe_sends_a_colour_no_build_accepts_and_names_no_session() {
        let probe: Value = serde_json::from_str(&tint_probe_req()).unwrap();
        assert_eq!(probe, json!({ "cmd": "session.tint", "args": { "tint": "-" } }));
    }

    #[test]
    fn the_tint_probe_tells_a_missing_verb_from_a_refused_colour() {
        assert!(!tint_probe_refusal("unknown command 'session.tint'"));
        assert!(tint_probe_refusal("session tint: unknown colour. Pass one of red, orange, yellow, green, blue, purple, gray, clear, or a #rrggbb (exactly 6 hex digits, the # optional). Nothing changed."));
    }

    #[test]
    fn a_hosted_session_is_attached_by_a_background_direct_command() {
        let v = |s: String| serde_json::from_str::<serde_json::Value>(&s).unwrap();
        assert_eq!(
            v(new_session_req("wsl.exe -e x")),
            json!({ "cmd": "session.new", "args": { "command": "wsl.exe -e x", "command-mode": "direct", "no-select": true } })
        );
        assert_eq!(
            attach_command("/mnt/d/p/claude/claude/remote-session/wsl/cc-session.sh", "AutoHotkey scripts"),
            Ok(r#"wsl.exe -e "/mnt/d/p/claude/claude/remote-session/wsl/cc-session.sh" "AutoHotkey scripts" windows start"#.to_string()),
            "a name with a space stays one argument"
        );
    }

    #[test]
    fn a_hosted_name_cannot_add_arguments() {
        assert_eq!(argv_quote(r#"a"b"#), r#""a\"b""#, "a quote is escaped");
        assert_eq!(argv_quote(r"a\"), r#""a\\""#, "a trailing backslash is doubled so it cannot escape the closing quote");
        assert_eq!(argv_quote(r#"a\"b"#), r#""a\\\"b""#, "backslashes before a quote are doubled, then the quote escaped");
        assert_eq!(argv_quote(r"a\b"), r#""a\b""#, "a backslash before anything else is literal");
        assert!(attach_command("/s.sh", "-x").is_err(), "a leading dash would read as an option");
        assert!(attach_command("/s.sh", "a\nb").is_err(), "a control character is refused");
        assert!(attach_command("/s.sh", "").is_err());
    }

    /// `tree` captured read-only from agwinterm 0.20.13.1 on 2026-10-02. The live
    /// tree had no split session, no context, no title and no renamed session, so
    /// session 3's name, context and title and the whole of session 4 are
    /// synthesized in the shape `HandleTree` emits: a status glyph as the
    /// surrogate-pair escape agwinterm writes, and a custom name beside the title
    /// the agent's console carries.
    const TREE: &str = r#"{"workspaces":[{"id":"dfa60a39-3fe2-4c90-ade4-a7bd1883b780","name":"workspace 1","active":true,"collapsed":false,"sessions":[
        {"id":"409d0a9a-e59d-47d4-a7e1-6270f9918635","name":"session 1","active":true,"status":"idle","statusChangedAt":1790932574,"foregroundShells":[null],"capturedCommands":{"409d0a9a-e59d-47d4-a7e1-6270f9918635":"\u0022C:\\WINDOWS\\system32\\wsl.exe\u0022 -d Ubuntu -- /mnt/c/src/tools/start.sh"},"paneCwds":{"409d0a9a-e59d-47d4-a7e1-6270f9918635":"C:\\src\\external\\agwinterm"}},
        {"id":"69892e75-7d33-4f18-b3af-df79e40ce7d9","name":"session 2","active":false,"status":"idle","statusChangedAt":1790932574,"foregroundShells":[null],"paneCwds":{"69892e75-7d33-4f18-b3af-df79e40ce7d9":"C:\\src\\claude"}},
        {"id":"c18abb52-0589-46ed-9010-4d2a552c7a86","name":"\ud83d\udd35 tauri-dashboard","active":false,"status":"idle","statusChangedAt":1790932574,"context":"Wire the context line \u2014 tests","title":"\ud83d\udd35 tauri-dashboard [68%]","paneCwds":{"c18abb52-0589-46ed-9010-4d2a552c7a86":"C:\\src\\tauri-dashboard"}},
        {"id":"7e0d3c11-2a5b-4c8e-9f10-3b2a1c4d5e6f","name":"session 4","active":false,"status":"idle","statusChangedAt":1790932574,"paneCwds":{"7e0d3c11-2a5b-4c8e-9f10-3b2a1c4d5e6f":"C:\\src\\transcripts"},"paneCount":2,"focusedPane":1,"splitRatios":[0.5],"paneIds":["7e0d3c11-2a5b-4c8e-9f10-3b2a1c4d5e6f","b1f2e3d4-5c6b-4a79-8e8f-9a0b1c2d3e4f"],"axis":"vertical"}
    ]}]}"#;

    fn tree() -> Value {
        serde_json::from_str(TREE).unwrap()
    }

    #[test]
    fn pipe_path_takes_a_bare_name_or_a_full_path() {
        assert_eq!(pipe_path(Some("agwinterm-dev")), r"\\.\pipe\agwinterm-dev");
        assert_eq!(pipe_path(Some(r"\\.\pipe\agwinterm-dev")), r"\\.\pipe\agwinterm-dev");
    }

    #[test]
    fn pipe_path_falls_back_to_the_release_pipe() {
        assert_eq!(pipe_path(None), DEFAULT_PIPE);
        assert_eq!(pipe_path(Some("  ")), DEFAULT_PIPE);
    }

    #[test]
    fn parse_reply_ok_object_ok_string_and_error() {
        assert_eq!(parse_reply(r#"{"ok":true,"result":"agwinterm 0.20.13.1"}"#), Ok(json!("agwinterm 0.20.13.1")));
        assert_eq!(parse_reply(r#"{"ok":true,"result":{"session":"s","context":null}}"#), Ok(json!({ "session": "s", "context": null })));
        assert_eq!(parse_reply(r#"{"ok":false,"error":"session not found; nothing changed"}"#), Err("session not found; nothing changed".to_string()));
        assert!(parse_reply("not json").is_err());
        assert!(parse_reply(r#"{"result":1}"#).is_err());
    }

    #[test]
    fn parse_windows_keeps_only_open_ones() {
        let r = json!({ "windows": [{ "id": "499dc388", "name": "", "open": true, "active": true }, { "id": "closed", "open": false }] });
        assert_eq!(parse_windows(&r), ["499dc388"]);
    }

    fn shell_of(t: &Value, id: &str) -> Shell {
        view_of(t, id).map_or(Shell::Unknown, |v| v.shell)
    }

    #[test]
    fn a_session_is_a_bare_shell_only_when_every_pane_says_so() {
        let mut t = tree();
        assert_eq!(shell_of(&t, "409d0a9a-e59d-47d4-a7e1-6270f9918635"), Shell::Occupied, "the live tree: a pane with a child process");
        assert_eq!(shell_of(&t, "c18abb52-0589-46ed-9010-4d2a552c7a86"), Shell::Unknown, "no foregroundShells at all");
        assert_eq!(view_of(&t, "gone"), None, "a session not in the tree");
        t["workspaces"][0]["sessions"][1]["foregroundShells"] = json!(["pwsh"]);
        assert_eq!(shell_of(&t, "69892e75-7d33-4f18-b3af-df79e40ce7d9"), Shell::Bare);
        t["workspaces"][0]["sessions"][3]["foregroundShells"] = json!(["pwsh", null]);
        assert_eq!(shell_of(&t, "7e0d3c11-2a5b-4c8e-9f10-3b2a1c4d5e6f"), Shell::Occupied, "a split with one busy pane");
    }

    #[test]
    fn a_sessions_title_is_its_focused_panes_program_title() {
        let t = tree();
        assert_eq!(view_of(&t, "c18abb52-0589-46ed-9010-4d2a552c7a86").unwrap().title.as_deref(), Some("🔵 tauri-dashboard [68%]"), "reported beside a name that hides it");
        assert_eq!(view_of(&t, "409d0a9a-e59d-47d4-a7e1-6270f9918635").unwrap().title, None, "absent when the pane has none");
    }

    #[test]
    fn the_tree_says_which_session_is_the_live_selection() {
        let t = tree();
        assert!(view_of(&t, "409d0a9a-e59d-47d4-a7e1-6270f9918635").unwrap().active, "the live tree's selected session");
        assert!(!view_of(&t, "69892e75-7d33-4f18-b3af-df79e40ce7d9").unwrap().active);
    }

    #[test]
    fn an_overlay_on_the_session_or_a_pane_covers_it() {
        let mut t = tree();
        let id = "409d0a9a-e59d-47d4-a7e1-6270f9918635";
        assert!(!view_of(&t, id).unwrap().covered, "the live tree has no overlay open");
        t["workspaces"][0]["sessions"][0]["overlay"] = json!(true);
        assert!(view_of(&t, id).unwrap().covered);
        let mut t = tree();
        t["workspaces"][0]["sessions"][0]["paneOverlays"] = json!(["left"]);
        assert!(view_of(&t, id).unwrap().covered);
    }

    #[test]
    fn the_frontmost_window_is_the_open_one_marked_active() {
        let r = json!({ "windows": [{ "id": "w1", "open": true, "active": false }, { "id": "w2", "open": true, "active": true }] });
        assert_eq!(active_window(&r).as_deref(), Some("w2"));
        assert_eq!(active_window(&json!({ "windows": [{ "id": "w1", "open": true, "active": false }] })), None, "no window in front");
        assert_eq!(active_window(&json!({ "windows": [{ "id": "w1", "open": false, "active": true }] })), None, "a closed window is not in front");
    }

    #[test]
    fn parse_tree_reads_the_live_shape() {
        let s = parse_tree(&tree());
        assert_eq!(s.len(), 4);
        assert_eq!(s[0], AgSession { target: "409d0a9a-e59d-47d4-a7e1-6270f9918635".into(), title: None, context: None, tint: None });
        assert_eq!(s[2], AgSession { target: "c18abb52-0589-46ed-9010-4d2a552c7a86".into(), title: Some("🔵 tauri-dashboard [68%]".into()), context: Some("Wire the context line — tests".into()), tint: None }, "the surrogate-pair escape decodes to the glyph");
        assert_eq!(s[3].target, "7e0d3c11-2a5b-4c8e-9f10-3b2a1c4d5e6f", "a split is addressed by its session id");
    }

    #[test]
    fn targets_address_by_window_and_session() {
        let t = targets_from("499dc388-2497-4072-b1d9-05a339f9a03b", &parse_tree(&tree()));
        assert_eq!(t[2], LabelTarget { key: "499dc388-2497-4072-b1d9-05a339f9a03b/c18abb52-0589-46ed-9010-4d2a552c7a86".into(), title: Some("🔵 tauri-dashboard [68%]".into()), context: Some("Wire the context line — tests".into()), budget: LabelBudget::Utf16(CONTEXT_MAX_UTF16), tint: None, tint_surfaces: TintSurfaces::NameOnly, attached_remote: false, parent: None, agent_gone: false });
        assert_eq!(split_key(&t[3].key), Some(("499dc388-2497-4072-b1d9-05a339f9a03b", "7e0d3c11-2a5b-4c8e-9f10-3b2a1c4d5e6f")));
    }

    #[test]
    fn request_wire_shapes() {
        let v = |s: String| serde_json::from_str::<Value>(&s).unwrap();
        assert_eq!(v(ping_req()), json!({ "cmd": "ping" }));
        assert_eq!(v(windows_req()), json!({ "cmd": "window.list" }));
        assert_eq!(v(tree_req("w")), json!({ "cmd": "tree", "window": "w" }));
        // `HandleSessionContext` reads `args.context` (`SessionContexts.Key`) and
        // `args.clear`, never both.
        assert_eq!(v(context_req("w", "s", "Fix the build")), json!({ "cmd": "session.context", "target": "s", "window": "w", "args": { "context": "Fix the build" } }));
        assert_eq!(v(clear_context_req("w", "s")), json!({ "cmd": "session.context", "target": "s", "window": "w", "args": { "clear": true } }));
        // `HandleType` reads `args.text`; `session.close` takes only its target.
        assert_eq!(v(type_req("w", "p", "/exit")), json!({ "cmd": "session.type", "target": "p", "window": "w", "args": { "text": "/exit" } }));
        assert_eq!(v(close_req("w", "s")), json!({ "cmd": "session.close", "target": "s", "window": "w" }));
        // `HandleText` reads `args.styles`, and with no `args.lines` the whole screen.
        assert_eq!(v(styled_text_req("w", "p")), json!({ "cmd": "session.text", "target": "p", "window": "w", "args": { "styles": true } }));
        assert!(!ping_req().contains('\n'), "the caller frames each request with one newline");
    }

    /// A session node as `tree` shows a CLEAN agent under WSL and tmux: the
    /// root shell has a child, so its `foregroundShells` entry is `null`.
    fn clean_agent() -> Value {
        json!({ "id": "S", "active": false, "title": "⚫ web", "foregroundShells": [null] })
    }

    #[test]
    fn a_clean_agent_in_a_single_pane_is_typed_into_by_its_session_id() {
        assert_eq!(close_pane(&clean_agent(), true), Ok(Pane { id: "S".into(), index: 0 }));
        let mut n = clean_agent();
        n["paneCwds"] = json!({ "P-survivor": "C:/src" });
        assert_eq!(close_pane(&n, true), Ok(Pane { id: "P-survivor".into(), index: 0 }), "a pane left by a split closing keeps its own id");
    }

    #[test]
    fn a_split_names_its_focused_pane_by_its_own_id() {
        let mut n = clean_agent();
        n["paneIds"] = json!(["S", "P2"]);
        n["focusedPane"] = json!(1);
        n["foregroundShells"] = json!(["pwsh", null]);
        assert_eq!(close_pane(&n, false), Ok(Pane { id: "P2".into(), index: 1 }));
    }

    #[test]
    fn a_close_is_refused_wherever_the_keystrokes_could_land_somewhere_else() {
        let refused = |edit: &dyn Fn(&mut Value), in_front: bool| {
            let mut n = clean_agent();
            edit(&mut n);
            close_pane(&n, in_front).is_err()
        };
        assert!(refused(&|n| n["active"] = json!(true), true), "on screen in the frontmost window");
        assert!(!refused(&|n| n["active"] = json!(true), false), "selected in a window behind another is not on screen");
        assert!(refused(&|n| n["overlay"] = json!(true), false));
        assert!(refused(&|n| n["paneOverlays"] = json!(["left"]), false));
        assert!(refused(&|n| n["foregroundShells"] = json!(["pwsh"]), false), "a bare shell would run /exit as a command");
        assert!(refused(&|n| n["title"] = json!("🔵 web"), false), "the title moved off CLEAN");
        assert!(refused(&|n| n["title"] = json!("⇄ ⚫ web"), false), "a remote session is its own machine's to close");
        assert!(refused(&|n| { n.as_object_mut().unwrap().remove("title"); }, false));
        let split = |n: &mut Value, other: Value| {
            n["paneIds"] = json!(["S", "P2"]);
            n["focusedPane"] = json!(1);
            n["foregroundShells"] = json!([other, null]);
        };
        assert!(refused(&|n| split(n, Value::Null), false), "the other pane runs something the close would end");
        assert!(!refused(&|n| split(n, json!("pwsh")), false), "a bare shell beside the agent may go");
    }

    #[test]
    fn a_command_keeps_the_typing_refusals_and_drops_the_close_ones() {
        let refused = |edit: &dyn Fn(&mut Value), in_front: bool| {
            let mut n = clean_agent();
            edit(&mut n);
            typing_pane(&n, in_front).is_err()
        };
        assert!(refused(&|n| n["active"] = json!(true), true), "on screen in the frontmost window");
        assert!(refused(&|n| n["overlay"] = json!(true), false));
        assert!(refused(&|n| n["foregroundShells"] = json!(["pwsh"]), false), "a bare shell would run the command");
        assert!(!refused(&|n| n["title"] = json!("🟢 web"), false), "a command does not need the row CLEAN");
        let split = |n: &mut Value| {
            n["paneIds"] = json!(["S", "P2"]);
            n["focusedPane"] = json!(1);
            n["foregroundShells"] = json!([null, null]);
        };
        let mut n = clean_agent();
        split(&mut n);
        assert_eq!(typing_pane(&n, false), Ok(Pane { id: "P2".into(), index: 1 }), "a busy pane beside the agent is not touched by typing");
    }

    /// A `session text --styles` result from plain row texts, each one run;
    /// a row given as `(text, true)` is faint.
    fn styled(rows: &[(&str, bool)]) -> Value {
        let rows: Vec<Value> = rows.iter().enumerate().map(|(i, (t, faint))| json!({ "row": i, "runs": [{ "col": 0, "text": t, "faint": faint }] })).collect();
        json!({ "cols": 80, "rows": rows })
    }

    const RULE: &str = "────────────────";

    #[test]
    fn an_empty_composer_reads_empty() {
        // The shape read off a live idle session on 2026-10-15: past output, the
        // composer between two rules, then the status lines under it.
        let s = styled(&[("> an earlier prompt", false), ("reply", false), (RULE, false), (">", false), (RULE, false), ("  ⏵⏵ auto mode on", false)]);
        assert_eq!(composer_text(&s).as_deref(), Some(""));
    }

    #[test]
    fn the_last_composer_on_screen_is_the_one_read() {
        // A box shaped like the composer earlier in the output, such as one a
        // reply quoted, is not the live composer under it.
        let s = styled(&[(RULE, false), ("> quoted draft", false), (RULE, false), ("reply", false), (RULE, false), (">", false), (RULE, false)]);
        assert_eq!(composer_text(&s).as_deref(), Some(""));
    }

    #[test]
    fn a_draft_reads_back_whole_and_a_placeholder_does_not_count() {
        let s = styled(&[(RULE, false), ("> fix the", false), ("  build", false), (RULE, false)]);
        assert_eq!(composer_text(&s).as_deref(), Some("fix the\n  build"));
        let placeholder = json!({ "rows": [{ "runs": [{ "text": RULE }] }, { "runs": [{ "text": "> " }, { "text": "Try \"refactor\"", "faint": true }] }, { "runs": [{ "text": RULE }] }] });
        assert_eq!(composer_text(&placeholder).as_deref(), Some(""));
        assert_eq!(composer_text(&styled(&[(RULE, false), ("❯ /exit", false), (RULE, false)])).as_deref(), Some("/exit"));
    }

    #[test]
    fn tmux_fill_beyond_a_smaller_window_is_not_text() {
        // The shape read off a live session on 2026-10-16 that the Mac was also
        // attached to: tmux drew the window at the Mac's width, edged it, and
        // filled the rest of each row, and the rows under the window, with `·`.
        let fill = "·".repeat(20);
        let rule = format!("{RULE}│{fill}");
        let s = styled(&[(&rule, false), (&format!(">\u{a0}   │{fill}"), false), (&rule, false), (&format!("  Memos (43)  │{fill}"), false), (&format!("{RULE}┘{fill}"), false), (&fill, false)]);
        assert_eq!(composer_text(&s).as_deref(), Some(""));
        let s = styled(&[(&rule, false), (&format!("> /exit   │{fill}"), false), (&rule, false)]);
        assert_eq!(composer_text(&s).as_deref(), Some("/exit"));
        let s = styled(&[(RULE, false), ("> a draft ending │", false), (RULE, false)]);
        assert_eq!(composer_text(&s).as_deref(), Some("a draft ending │"), "an edge with no fill after it is the draft's own");
        let s = styled(&[(RULE, false), ("> wait…··", false), (RULE, false)]);
        assert_eq!(composer_text(&s).as_deref(), Some("wait…··"), "dots with no edge before them are the draft's own");
    }

    #[test]
    fn no_composer_on_screen_reads_none() {
        assert_eq!(composer_text(&styled(&[("PS C:\\> ", false)])), None);
        assert_eq!(composer_text(&styled(&[("> an earlier prompt", false), ("reply", false)])), None, "a past prompt has no rule above it");
        assert_eq!(composer_text(&styled(&[(RULE, false), ("> text", false)])), None, "no rule closes it");
    }

    #[test]
    fn the_agent_is_gone_once_its_pane_is_a_bare_shell() {
        let mut n = clean_agent();
        assert!(!agent_gone(&n, 0));
        n["foregroundShells"] = json!(["pwsh"]);
        assert!(agent_gone(&n, 0));
        assert!(!agent_gone(&n, 1), "a pane the tree does not list is not known to be a shell");
    }

    #[test]
    fn the_agent_is_gone_once_its_pane_has_exited() {
        let mut n = clean_agent();
        n["foregroundShells"] = json!([null]);
        let id = n["id"].as_str().unwrap().to_string();
        assert!(!agent_gone(&n, 0), "a null shell alone is a live agent under WSL");
        n["exitedPanes"] = json!([id]);
        assert!(agent_gone(&n, 0));
        n["exitedPanes"] = json!(["P-survivor"]);
        assert!(agent_gone(&n, 0), "an unsplit session's one pane need not carry the session id");
        assert!(!agent_gone(&n, 1));
        n["paneIds"] = json!(["S", "P2"]);
        n["foregroundShells"] = json!([null, null]);
        n["exitedPanes"] = json!(["P2"]);
        assert!(!agent_gone(&n, 0));
        assert!(agent_gone(&n, 1), "a split names each pane by its paneIds entry");
    }
}
