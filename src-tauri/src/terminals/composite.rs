//! Several adapters answering as one.
//!
//! On Windows several terminals can host a session at once: Windows Terminal,
//! whose adapter answers restore and the stale check; agwinterm, whose adapter
//! answers labelling; both of those answer attention; and the WSL tmux server,
//! whose adapter closes the sessions no terminal here shows and starts one
//! where nothing runs.
//! [`super::for_platform`] still returns one adapter, so every consumer keeps
//! asking one question of one thing and none of them learns there are several. What it costs is a stated rule per method for turning
//! several answers into one, and each rule is below beside the method it governs.
//!
//! **Children must not collide on what they mint.** A surface key goes out
//! unprefixed, because three readers already hold surface keys and compare them
//! for equality, so each child must use its own prefix (Windows Terminal mints
//! `hwnd:`, agwinterm mints none). A label key, and a close key, goes out as
//! `"{child name}|{child key}"`, since [`Composite::write_label`] and
//! [`Composite::close_session`] read it back and need to know whose it is;
//! a child that closes without labelling (tmux) mints only close keys. An [`Observation`] is passed on as the
//! child made it, carrying that child's slug, so the decision log says which
//! terminal saw what rather than naming the set.

use std::sync::mpsc::Sender;

use super::{Attached, CloseTarget, FrontReading, HostedSession, LabelTarget, LabelWrite, Launched, Observation, TerminalAdapter, TerminalSession, TitleLanding, TitleWrite, FALLBACK_STALE_REMEDY};

pub struct Composite {
    name: &'static str,
    children: Vec<Box<dyn TerminalAdapter>>,
}

impl Composite {
    /// The child that minted `key`, and the key as that child knows it: the
    /// routing every key-addressed method shares.
    fn child_for<'k>(&self, key: &'k str) -> Result<(&dyn TerminalAdapter, &'k str), String> {
        let (child, inner) = route_key(key).ok_or_else(|| format!("key {key:?} names no terminal"))?;
        let target = self.children.iter().find(|c| c.name() == child).ok_or_else(|| format!("no terminal named {child:?} is in this set"))?;
        Ok((target.as_ref(), inner))
    }

    /// `name` is the slug the decision log carries for the whole set. It is the
    /// caller's to choose so that wrapping an existing adapter keeps the slug its
    /// consumers already log under.
    pub fn new(name: &'static str, children: Vec<Box<dyn TerminalAdapter>>) -> Self {
        Self { name, children }
    }
}

/// The union of the children that answered, or `None` when none did.
///
/// The rule `sessions`, `front_readings`, `label_targets` and `close_targets`
/// share, because all four draw the same line: `None` is "could not look" and `Some` is a finding.
/// One child that could not look does not make the others' findings unknown, so
/// it is skipped rather than allowed to veto; only a set where nobody looked is a
/// failure to look. That keeps restore's retry gate where it was: a child that
/// never answers this question contributes nothing, and the answer is whatever
/// the others say, `Some(vec![])` included.
fn combine_capability<T>(answers: impl IntoIterator<Item = Option<Vec<T>>>) -> Option<Vec<T>> {
    answers.into_iter().fold(None, |acc, answer| match (acc, answer) {
        (Some(mut all), Some(more)) => {
            all.extend(more);
            Some(all)
        }
        (acc, answer) => acc.or(answer),
    })
}

/// The union of the children's answers to an `Option<bool>` capability: any
/// `Some(true)` makes it true, and `Some(false)` needs every child to have
/// answered, since a child that could not be asked leaves the answer open
/// rather than settling it as a no. `can_label` and `can_tint` both take it.
fn combine_flag(answers: impl IntoIterator<Item = Option<bool>>) -> Option<bool> {
    let answers: Vec<Option<bool>> = answers.into_iter().collect();
    if answers.contains(&Some(true)) {
        return Some(true);
    }
    answers.iter().all(Option::is_some).then_some(false)
}

/// The child name and the child's own key inside a label or close key this
/// composite minted, or `None` for a key it did not mint.
fn route_key(key: &str) -> Option<(&str, &str)> {
    key.split_once('|')
}

/// The first remedy a child wrote for itself, else the generic one.
///
/// One string has to serve every stale alert, because the flag does not record
/// which terminal raised it. That holds because only Windows Terminal implements
/// `front_readings`, so only it can raise the flag; a second child that did would
/// need the flag to carry its terminal first.
fn first_specific_remedy(remedies: impl IntoIterator<Item = &'static str>) -> &'static str {
    remedies.into_iter().find(|r| *r != FALLBACK_STALE_REMEDY).unwrap_or(FALLBACK_STALE_REMEDY)
}

impl TerminalAdapter for Composite {
    fn name(&self) -> &'static str {
        self.name
    }

    fn sessions(&self) -> Option<Vec<TerminalSession>> {
        combine_capability(self.children.iter().map(|c| c.sessions()))
    }

    /// Every child's observations, concatenated, each still carrying the slug of
    /// the child that made it. Each child keeps its own diff state, so nothing is
    /// lost or doubled by asking them in turn.
    fn poll(&mut self, now_ms: i64) -> Vec<Observation> {
        self.children.iter_mut().flat_map(|c| c.poll(now_ms)).collect()
    }

    /// Every child gets the sink, so whichever terminal sees an edge reports it.
    fn watch(&self, sink: Sender<Observation>) {
        for c in &self.children {
            c.watch(sink.clone());
        }
    }

    fn front_readings(&self) -> Option<Vec<FrontReading>> {
        combine_capability(self.children.iter().map(|c| c.front_readings()))
    }

    fn stale_remedy(&self) -> &'static str {
        first_specific_remedy(self.children.iter().map(|c| c.stale_remedy()))
    }

    /// The first child that recognizes the console. A console is rendered by at
    /// most one terminal, so a second answer could only be a mistake, and asking
    /// no further keeps the call as cheap as the trait requires.
    fn attached_surface(&self, pid: u32) -> Option<String> {
        self.children.iter().find_map(|c| c.attached_surface(pid))
    }

    /// Every child, on the calling thread, since any of them may be asked for
    /// `front_readings` from it.
    fn prepare_reader(&self) {
        for c in &self.children {
            c.prepare_reader();
        }
    }

    /// Whether any child has a context line: one that does is enough for the
    /// worker to have something to ask.
    fn can_label(&self) -> Option<bool> {
        combine_flag(self.children.iter().map(|c| c.can_label()))
    }

    fn label_targets(&self) -> Option<Vec<LabelTarget>> {
        combine_capability(self.children.iter().map(|c| {
            let child = c.name();
            c.label_targets().map(|ts| ts.into_iter().map(|t| LabelTarget { key: format!("{child}|{}", t.key), parent: t.parent.map(|p| format!("{child}|{p}")), ..t }).collect())
        }))
    }

    fn write_label(&self, key: &str, write: &LabelWrite) -> Result<(), String> {
        let (target, inner) = self.child_for(key)?;
        target.write_label(inner, write)
    }

    /// Whether any child can tint a session's row.
    fn can_tint(&self) -> Option<bool> {
        combine_flag(self.children.iter().map(|c| c.can_tint()))
    }

    fn write_tint(&self, key: &str, tint: Option<&super::Tint>) -> Result<(), String> {
        let (target, inner) = self.child_for(key)?;
        target.write_tint(inner, tint)
    }

    /// Whether any child can nest a session under another.
    fn can_nest(&self) -> Option<bool> {
        combine_flag(self.children.iter().map(|c| c.can_nest()))
    }

    /// Routed by `key`, and refused where `parent` belongs to another child,
    /// since no terminal nests a session under another terminal's.
    fn nest_session(&self, key: &str, parent: Option<&str>) -> Result<(), String> {
        let (target, inner) = self.child_for(key)?;
        let parent = match parent {
            Some(p) => {
                let (owner, inner_parent) = self.child_for(p)?;
                if owner.name() != target.name() {
                    return Err(format!("{p:?} is another terminal's session"));
                }
                Some(inner_parent)
            }
            None => None,
        };
        target.nest_session(inner, parent)
    }

    /// Each child's own `close_targets`, never derived from the composite's
    /// label targets: a child can host sessions it cannot label, and those
    /// would be lost.
    fn close_targets(&self) -> Option<Vec<CloseTarget>> {
        combine_capability(self.children.iter().map(|c| {
            let child = c.name();
            c.close_targets().map(|ts| ts.into_iter().map(|t| CloseTarget { key: format!("{child}|{}", t.key), ..t }).collect())
        }))
    }

    /// Routed to the child that minted the key, as `write_label` is.
    fn close_session(&self, key: &str) -> Result<(), String> {
        let (target, inner) = self.child_for(key)?;
        target.close_session(inner)
    }

    /// True when any child can close: a key from a child that cannot is
    /// refused by that child's `close_session`.
    fn can_close(&self) -> bool {
        self.children.iter().any(|c| c.can_close())
    }

    /// Routed to the child that minted the key, as `close_session` is.
    fn type_command(&self, key: &str, command: super::composer::Command) -> Result<(), String> {
        let (target, inner) = self.child_for(key)?;
        target.type_command(inner, command)
    }

    /// True when any child can type, as `can_close` is.
    fn can_type_command(&self) -> bool {
        self.children.iter().any(|c| c.can_type_command())
    }

    fn can_launch(&self) -> bool {
        self.children.iter().any(|c| c.can_launch())
    }

    fn can_write_title(&self) -> bool {
        self.children.iter().any(|c| c.can_write_title())
    }

    /// The first child that can write a title, in the order the set was built,
    /// as for `launch`: a title is written once, and the landing it returns goes
    /// back unprefixed, since only that child is ever handed one.
    fn write_title(&self, landing: Option<&TitleLanding>, candidates: &[u32], title: &str) -> Option<TitleWrite> {
        self.children.iter().find(|c| c.can_write_title())?.write_title(landing, candidates, title)
    }

    /// The first child that can launch, in the order the set was built: a
    /// session is started once, so the order is the preference.
    fn launch(&self, dir: &std::path::Path, select: bool) -> Result<Launched, String> {
        let child = self.children.iter().find(|c| c.can_launch()).ok_or_else(|| "no terminal in this set can start a session".to_string())?;
        let name = child.name();
        child.launch(dir, select).map(|l| Launched { key: l.key.map(|k| format!("{name}|{k}")), ..l })
    }

    fn launch_unrealized(&self, key: &str) -> bool {
        self.child_for(key).is_ok_and(|(target, inner)| target.launch_unrealized(inner))
    }

    fn discard_launch(&self, key: &str) {
        if let Ok((target, inner)) = self.child_for(key) {
            target.discard_launch(inner);
        }
    }

    fn can_attach_hosted(&self) -> bool {
        self.children.iter().any(|c| c.can_attach_hosted())
    }

    /// The first child that can attach, in the order the set was built, as
    /// `launch` is routed.
    fn attach_hosted(&self, name: &str) -> Result<Attached, String> {
        let child = self.children.iter().find(|c| c.can_attach_hosted()).ok_or_else(|| "no terminal in this set can attach a hosted session".to_string())?;
        child.attach_hosted(name)
    }

    fn can_report_hosted(&self) -> bool {
        self.children.iter().any(|c| c.can_report_hosted())
    }

    /// The first child that hosts sessions, as `launch` is routed.
    fn hosted_session_of(&self, dir: &str) -> Result<Option<HostedSession>, String> {
        match self.children.iter().find(|c| c.can_report_hosted()) {
            Some(child) => child.hosted_session_of(dir),
            None => Ok(None),
        }
    }

    fn can_show_servers(&self) -> bool {
        self.children.iter().any(|c| c.can_show_servers())
    }

    /// The first child that can show servers, as `launch` is routed. The
    /// session address is unprefixed, since the dashboard did not mint it.
    fn show_servers(&self, session: &str, ports: &[u16], daemons: &[String], badged: bool, expire_after: std::time::Duration) -> Result<super::ServersShown, String> {
        let child = self.children.iter().find(|c| c.can_show_servers()).ok_or_else(|| "no terminal in this set can show a dev server".to_string())?;
        child.show_servers(session, ports, daemons, badged, expire_after)
    }

    /// The child `show_servers` is routed to, so every address listed is one
    /// that child will take back.
    fn server_targets(&self) -> Option<Vec<super::ServerTarget>> {
        self.children.iter().find(|c| c.can_show_servers())?.server_targets()
    }
}

#[cfg(test)]
mod tests {
    use super::super::LabelBudget;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A child whose every answer is set by the test.
    #[derive(Default)]
    struct Fake {
        name: &'static str,
        sessions: Option<Vec<TerminalSession>>,
        remedy: Option<&'static str>,
        surface: Option<String>,
        targets: Option<Vec<LabelTarget>>,
        labels: bool,
        closes: bool,
        launches: bool,
        writes: Arc<Mutex<Vec<(String, LabelWrite)>>>,
        watched: Arc<Mutex<u32>>,
    }

    impl TerminalAdapter for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn sessions(&self) -> Option<Vec<TerminalSession>> {
            self.sessions.clone()
        }
        fn poll(&mut self, now_ms: i64) -> Vec<Observation> {
            vec![Observation { terminal: self.name, session: tab(self.name), at_ms: now_ms, ..crate::terminals::verdict_tests::input() }]
        }
        fn watch(&self, sink: Sender<Observation>) {
            *self.watched.lock().unwrap() += 1;
            sink.send(Observation { terminal: self.name, session: tab(self.name), at_ms: 0, ..crate::terminals::verdict_tests::departure() }).unwrap();
        }
        fn stale_remedy(&self) -> &'static str {
            self.remedy.unwrap_or(FALLBACK_STALE_REMEDY)
        }
        fn attached_surface(&self, _pid: u32) -> Option<String> {
            self.surface.clone()
        }
        fn can_label(&self) -> Option<bool> {
            Some(self.labels)
        }
        fn label_targets(&self) -> Option<Vec<LabelTarget>> {
            self.targets.clone()
        }
        fn write_label(&self, key: &str, write: &LabelWrite) -> Result<(), String> {
            self.writes.lock().unwrap().push((key.to_string(), write.clone()));
            Ok(())
        }
        fn can_close(&self) -> bool {
            self.closes
        }
        fn close_session(&self, key: &str) -> Result<(), String> {
            self.writes.lock().unwrap().push((format!("close {key}"), LabelWrite::ClearContext));
            Ok(())
        }
        fn can_type_command(&self) -> bool {
            self.closes
        }
        fn type_command(&self, key: &str, command: crate::terminals::composer::Command) -> Result<(), String> {
            self.writes.lock().unwrap().push((format!("{} {key}", command.text()), LabelWrite::ClearContext));
            Ok(())
        }
        fn can_launch(&self) -> bool {
            self.launches
        }
        fn can_write_title(&self) -> bool {
            self.launches
        }
        fn write_title(&self, landing: Option<&TitleLanding>, _candidates: &[u32], title: &str) -> Option<TitleWrite> {
            self.writes.lock().unwrap().push((format!("title {title} {landing:?}"), LabelWrite::ClearContext));
            Some(TitleWrite { ok: true, via: None, host: None, landing: TitleLanding::Tty(self.name.to_string()) })
        }
        fn launch(&self, _dir: &std::path::Path, _select: bool) -> Result<Launched, String> {
            Ok(Launched { key: Some(format!("{}-session", self.name)), hosted_name: Some(format!("{}-hosted", self.name)) })
        }
        fn can_attach_hosted(&self) -> bool {
            self.launches
        }
        fn attach_hosted(&self, name: &str) -> Result<Attached, String> {
            self.writes.lock().unwrap().push((format!("attach {name}"), LabelWrite::ClearContext));
            Ok(Attached::Opened)
        }
        fn can_report_hosted(&self) -> bool {
            self.launches
        }
        fn hosted_session_of(&self, dir: &str) -> Result<Option<HostedSession>, String> {
            Ok(Some(HostedSession { name: format!("{}-{dir}", self.name), watched_elsewhere: false }))
        }
        fn launch_unrealized(&self, key: &str) -> bool {
            key == format!("{}-session", self.name)
        }
        fn discard_launch(&self, key: &str) {
            self.writes.lock().unwrap().push((format!("discard {key}"), LabelWrite::ClearContext));
        }
    }

    /// A child that can close sessions it never labels, the way tmux does.
    struct CloseOnly(Vec<CloseTarget>);

    impl TerminalAdapter for CloseOnly {
        fn name(&self) -> &'static str {
            "tmux"
        }
        fn sessions(&self) -> Option<Vec<TerminalSession>> {
            None
        }
        fn poll(&mut self, _now_ms: i64) -> Vec<Observation> {
            Vec::new()
        }
        fn close_targets(&self) -> Option<Vec<CloseTarget>> {
            Some(self.0.clone())
        }
    }

    fn tab(title: &str) -> TerminalSession {
        TerminalSession { cwd: None, title: Some(title.to_string()) }
    }

    fn target(key: &str) -> LabelTarget {
        LabelTarget { key: key.to_string(), title: Some("🔵 x".to_string()), context: None, budget: LabelBudget::Utf16(200), tint: None, tint_surfaces: super::super::TintSurfaces::IconAndName, attached_remote: false, parent: None, agent_gone: false }
    }

    fn composite(children: Vec<Fake>) -> Composite {
        Composite::new("windows", children.into_iter().map(|c| Box::new(c) as Box<dyn TerminalAdapter>).collect())
    }

    #[test]
    fn combine_capability_is_none_only_when_nobody_looked() {
        assert_eq!(combine_capability::<u8>([None, None]), None);
        assert_eq!(combine_capability::<u8>([None, Some(vec![])]), Some(vec![]));
        assert_eq!(combine_capability::<u8>([Some(vec![])]), Some(vec![]));
        assert_eq!(combine_capability([Some(vec![1, 2]), None, Some(vec![3])]), Some(vec![1, 2, 3]), "the union keeps each child's order, children in turn");
    }

    #[test]
    fn restore_answer_is_unchanged_when_agwinterm_declines() {
        // agwinterm answers `None` to `sessions` because it is not a restore
        // witness. The console's answer must come through exactly as it did when
        // it was the only adapter, its retry-gating `None` included.
        let agw = || Fake { name: "agwinterm", ..Fake::default() };
        let console = |s: Option<Vec<TerminalSession>>| Fake { name: "windows", sessions: s, ..Fake::default() };
        assert_eq!(composite(vec![console(Some(vec![tab("🟢 x")])), agw()]).sessions(), Some(vec![tab("🟢 x")]));
        assert_eq!(composite(vec![console(Some(vec![])), agw()]).sessions(), Some(vec![]));
        assert_eq!(composite(vec![console(None), agw()]).sessions(), None, "a console that could not look still asks restore to retry");
    }

    #[test]
    fn keys_round_trip_through_the_child_prefix() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let c = composite(vec![
            Fake { name: "windows", ..Fake::default() },
            Fake { name: "agwinterm", targets: Some(vec![target("w1/p1")]), writes: writes.clone(), ..Fake::default() },
        ]);
        let targets = c.label_targets().unwrap();
        assert_eq!(targets.iter().map(|t| t.key.as_str()).collect::<Vec<_>>(), ["agwinterm|w1/p1"]);
        c.write_label(&targets[0].key, &LabelWrite::ClearContext).unwrap();
        assert_eq!(*writes.lock().unwrap(), vec![("w1/p1".to_string(), LabelWrite::ClearContext)], "the child gets back exactly the key it minted");
    }

    #[test]
    fn a_close_reaches_the_child_that_minted_the_key_and_any_closing_child_makes_the_set_close() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let c = composite(vec![Fake { name: "windows", ..Fake::default() }, Fake { name: "agwinterm", closes: true, writes: writes.clone(), ..Fake::default() }]);
        assert!(c.can_close());
        c.close_session("agwinterm|w1/p1").unwrap();
        assert_eq!(writes.lock().unwrap()[0].0, "close w1/p1");
        assert!(c.close_session("kitty|w1/p1").is_err());
        assert!(!composite(vec![Fake { name: "windows", ..Fake::default() }]).can_close());
    }

    #[test]
    fn a_typed_command_reaches_the_child_that_minted_the_key() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let c = composite(vec![Fake { name: "windows", ..Fake::default() }, Fake { name: "tmux", closes: true, writes: writes.clone(), ..Fake::default() }]);
        assert!(c.can_type_command());
        c.type_command("tmux|cc-x", crate::terminals::composer::Command::Clear).unwrap();
        assert_eq!(writes.lock().unwrap()[0].0, "/clear cc-x");
        assert!(c.type_command("kitty|cc-x", crate::terminals::composer::Command::Clear).is_err());
        assert!(!composite(vec![Fake { name: "windows", ..Fake::default() }]).can_type_command());
    }

    #[test]
    fn a_title_is_written_once_by_the_first_child_that_can_and_its_landing_goes_back_unprefixed() {
        let first = Arc::new(Mutex::new(Vec::new()));
        let second = Arc::new(Mutex::new(Vec::new()));
        let c = composite(vec![
            Fake { name: "agwinterm", ..Fake::default() },
            Fake { name: "windows", launches: true, writes: first.clone(), ..Fake::default() },
            Fake { name: "tmux", launches: true, writes: second.clone(), ..Fake::default() },
        ]);
        assert!(c.can_write_title());
        let landing = TitleLanding::Tty("prior".to_string());
        let written = c.write_title(Some(&landing), &[1], "t").expect("a child wrote it");
        assert_eq!(written.landing, TitleLanding::Tty("windows".to_string()));
        assert_eq!(first.lock().unwrap()[0].0, format!("title t {:?}", Some(&landing)), "the landing reaches the child as it was handed back");
        assert!(second.lock().unwrap().is_empty(), "a title is written once");
        let none = composite(vec![Fake { name: "agwinterm", ..Fake::default() }]);
        assert!(!none.can_write_title());
        assert!(none.write_title(None, &[1], "t").is_none());
    }

    #[test]
    fn a_launch_goes_to_the_first_child_that_can_launch_and_its_key_routes_back() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let c = composite(vec![
            Fake { name: "windows", ..Fake::default() },
            Fake { name: "tmux", launches: true, writes: writes.clone(), ..Fake::default() },
            Fake { name: "agwinterm", launches: true, ..Fake::default() },
        ]);
        assert!(c.can_launch());
        let launched = c.launch(std::path::Path::new("/p"), false).unwrap();
        let key = launched.key.unwrap();
        assert_eq!(key, "tmux|tmux-session", "the order the set was built in is the preference");
        assert_eq!(launched.hosted_name.as_deref(), Some("tmux-hosted"), "the hosted name crosses machines, so it goes out unprefixed");
        assert!(c.launch_unrealized(&key), "the child that minted the key answers for it");
        c.discard_launch(&key);
        assert_eq!(writes.lock().unwrap()[0].0, "discard tmux-session");
        assert!(c.can_attach_hosted());
        c.attach_hosted("web").unwrap();
        assert_eq!(writes.lock().unwrap()[1].0, "attach web", "an attach goes to the first child that can, like a launch");
        assert!(c.can_report_hosted());
        assert_eq!(c.hosted_session_of("/p").unwrap().map(|h| h.name).as_deref(), Some("tmux-/p"), "a hosted lookup goes to the first child that hosts");
        assert!(!c.launch_unrealized("kitty|x"), "a key naming no child is not known to be dead");
        let none = composite(vec![Fake { name: "windows", ..Fake::default() }]);
        assert!(!none.can_launch());
        assert!(none.launch(std::path::Path::new("/p"), false).is_err());
        assert!(!none.can_attach_hosted());
        assert!(none.attach_hosted("web").is_err());
        assert!(!none.can_report_hosted());
        assert_eq!(none.hosted_session_of("/p"), Ok(None), "a set that hosts nothing finds no hosted session");
    }

    #[test]
    fn a_child_that_closes_without_labelling_adds_close_targets_and_no_label_targets() {
        // agwinterm's close targets come from the trait's default over its label
        // targets, which the fake does not override.
        let agw = Fake { name: "agwinterm", targets: Some(vec![target("w1/p1")]), ..Fake::default() };
        let tmux = CloseOnly(vec![CloseTarget { key: "cc-x".into(), title: Some("⚫ x".into()) }]);
        let c = Composite::new("windows", vec![Box::new(agw), Box::new(tmux)]);
        assert_eq!(c.label_targets().unwrap().iter().map(|t| t.key.as_str()).collect::<Vec<_>>(), ["agwinterm|w1/p1"]);
        assert_eq!(c.close_targets().unwrap().iter().map(|t| t.key.as_str()).collect::<Vec<_>>(), ["agwinterm|w1/p1", "tmux|cc-x"]);
    }

    #[test]
    fn an_unknown_prefix_routes_nowhere() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let c = composite(vec![Fake { name: "agwinterm", writes: writes.clone(), ..Fake::default() }]);
        assert!(c.write_label("kitty|w1/p1", &LabelWrite::ClearContext).is_err());
        assert!(c.write_label("no separator", &LabelWrite::ClearContext).is_err());
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn the_set_labels_when_any_child_does() {
        assert_eq!(composite(vec![Fake { name: "windows", ..Fake::default() }]).can_label(), Some(false), "a terminal that never overrides it has no context line");
        assert_eq!(
            composite(vec![Fake { name: "windows", ..Fake::default() }, Fake { name: "agwinterm", labels: true, ..Fake::default() }]).can_label(),
            Some(true)
        );
    }

    #[test]
    fn first_specific_remedy_wins() {
        let c = composite(vec![Fake { name: "agwinterm", ..Fake::default() }, Fake { name: "windows", remedy: Some("reset the tab"), ..Fake::default() }]);
        assert_eq!(c.stale_remedy(), "reset the tab");
        assert_eq!(composite(vec![Fake { name: "a", ..Fake::default() }]).stale_remedy(), FALLBACK_STALE_REMEDY);
    }

    #[test]
    fn attached_surface_takes_the_first_some() {
        let c = composite(vec![
            Fake { name: "a", ..Fake::default() },
            Fake { name: "b", surface: Some("hwnd:1".to_string()), ..Fake::default() },
            Fake { name: "c", surface: Some("hwnd:2".to_string()), ..Fake::default() },
        ]);
        assert_eq!(c.attached_surface(7), Some("hwnd:1".to_string()));
    }

    #[test]
    fn watch_gives_every_child_the_sink() {
        let (a, b) = (Arc::new(Mutex::new(0)), Arc::new(Mutex::new(0)));
        let c = composite(vec![Fake { name: "a", watched: a.clone(), ..Fake::default() }, Fake { name: "b", watched: b.clone(), ..Fake::default() }]);
        let (tx, rx) = mpsc::channel();
        c.watch(tx);
        assert_eq!((*a.lock().unwrap(), *b.lock().unwrap()), (1, 1));
        let terminals: Vec<_> = rx.try_iter().map(|o| o.terminal).collect();
        assert_eq!(terminals, ["a", "b"], "each observation names the child that saw it, not the set");
    }

    #[test]
    fn poll_concatenates_every_child() {
        let mut c = composite(vec![Fake { name: "a", ..Fake::default() }, Fake { name: "b", ..Fake::default() }]);
        let terminals: Vec<_> = c.poll(5).into_iter().map(|o| o.terminal).collect();
        assert_eq!(terminals, ["a", "b"], "each observation names the child that saw it, not the set");
    }
}
