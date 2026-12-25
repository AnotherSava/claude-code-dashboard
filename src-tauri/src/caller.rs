//! Which local Claude Code session called this dashboard's loopback server.
//!
//! `POST /api/message` used to take the sender's name from the request body, so
//! any process on this machine could send as any agent, and the envelope said
//! so. This module answers the question from the kernel instead. A loopback TCP
//! connection's client endpoint is owned by one process, and both platforms
//! publish that ownership to an unprivileged caller of the same user: Windows
//! in `GetExtendedTcpTable`'s owner-pid table, macOS through `lsof`, which reads
//! it from libproc. Measured 2026-11-29 against the running dashboards, the
//! lookup took 0.5 ms on Windows and 13 ms on macOS, and on both it named the
//! calling process. That is the same provenance a named pipe's
//! `GetNamedPipeClientProcessId` or a Unix socket's `LOCAL_PEERPID` would give,
//! so the route keeps its transport, and every helper that reaches the
//! dashboard through one HTTP client keeps working unchanged.
//!
//! From that pid the walk is the one the hook already makes for `agent_pid`:
//! up the parent chain to the nearest live Claude Code image, then that
//! process's record in Claude Code's session registry, then the row it writes
//! to. Two further checks make the registry usable as evidence rather than as
//! a file anyone of this user could write: no second live record may write to
//! the same row ([`crate::session_registry::CallerLookup::Shared`]), and the
//! process must be a member of that row as the hook stream taught it
//! ([`CallerRefusal::NotMember`]).
//!
//! What it does not hold against is stated in the envelope rather than here
//! alone: code running as the same OS user that sets out to impersonate a
//! session can run under it, can on Windows name it as its parent process, or
//! can write into the process itself. What it rules out is a process outside
//! any Claude Code session, and one that only writes a name into a field.

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::liveness::{self, Proc};
use crate::session_registry::{CallerLookup, CallerSession};

/// The sending session as the sending dashboard resolved it. Rides the relay
/// envelope, the caller's receipt and the receiving dashboard's ledger.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSender {
    /// The dashboard row the session writes to: what `from_agent` and the reply
    /// address are minted from.
    pub project: String,
    /// The session's own name, as Claude Code's registry holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub resolved_via: ResolvedVia,
}

/// How a [`ResolvedSender`] was established. One way today; an unrecognised
/// value from a later build parses as [`ResolvedVia::Other`] rather than failing
/// the whole envelope, and every reader treats it as not resolved.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedVia {
    /// From the kernel's owner of the caller's loopback connection.
    KernelPid,
    #[serde(other)]
    Other,
}

impl ResolvedSender {
    /// Whether this is a resolution this build recognises. A sender from a
    /// later build naming another method has resolved something this build
    /// cannot describe, so it is reported as not resolved.
    pub fn is_kernel_resolved(&self) -> bool {
        self.resolved_via == ResolvedVia::KernelPid
    }

    /// Whether a receiver counts this as the resolution of an envelope whose
    /// sender name is `from_agent`: one this build recognises, naming that same
    /// project. A resolution naming another project is inconsistent with its
    /// own envelope and is read as none. The one rule `peer_message::build_content`
    /// (the header the session is shown) and `sync::record_received` (what
    /// `GET /api/message/received` reports) both apply, so the two cannot
    /// disagree about whether a sender was resolved.
    pub fn resolves(&self, from_agent: &str) -> bool {
        self.is_kernel_resolved() && self.project == from_agent
    }
}

/// Both ends of a connection to the loopback server, which is what the owner
/// lookup matches a table row against. `local` is `None` only where the
/// accepted socket could not report its own address.
#[derive(Clone, Copy, Debug)]
pub struct LoopbackConn {
    pub peer: SocketAddr,
    pub local: Option<SocketAddr>,
}

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>> for LoopbackConn {
    fn connect_info(stream: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Self { peer: *stream.remote_addr(), local: stream.io().local_addr().ok() }
    }
}

/// Why a caller could not be named. Each is a refusal with its own slug,
/// because each has a different fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerRefusal {
    /// The connection did not come from this machine's loopback.
    NotLoopback,
    /// No live Claude Code process is among the caller's ancestors.
    NotInSession,
    /// A Claude Code process with no record in the session registry.
    SessionUnregistered,
    /// More than one live registry record writes to the caller's row.
    SessionShared { sessions: usize },
    /// The registry places the process in a session the hook stream never
    /// made a member of that row, or made a member of another one.
    NotMember { row: String, member_of: Option<String> },
    /// The connection's owners resolve to more than one session, or some to a
    /// session and some to none.
    Ambiguous,
    /// A table this needs could not be read; nothing was established.
    Unresolved(String),
}

impl CallerRefusal {
    pub fn slug(&self) -> &'static str {
        match self {
            Self::NotLoopback => "caller_not_loopback",
            Self::NotInSession => "caller_not_in_session",
            Self::SessionUnregistered => "caller_session_unregistered",
            Self::SessionShared { .. } => "caller_session_shared",
            Self::NotMember { .. } => "caller_not_member",
            Self::Ambiguous => "caller_ambiguous",
            Self::Unresolved(_) => "caller_unresolved",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::NotLoopback => "the request did not come from this machine's loopback, so no local process can be named as its sender".into(),
            Self::NotInSession => "the calling process runs under no live Claude Code session, so there is no sender to name; send from inside a session".into(),
            Self::SessionUnregistered => {
                "the calling process runs under a Claude Code process that has no record in the session registry (a headless `claude -p` writes none), so its session cannot be named".into()
            }
            Self::SessionShared { sessions } => format!(
                "{sessions} live session-registry records write to the caller's row, so which session sent this cannot be told apart; a record forged beside a real session reads the same way, so close the spare session"
            ),
            Self::NotMember { row, member_of: None } => format!(
                "the calling session writes to row \"{row}\", but this dashboard has had no hook event from its process yet; send again after the session's next prompt"
            ),
            Self::NotMember { row, member_of: Some(other) } => {
                format!("the session registry places the calling session on row \"{row}\", but its hook events made it a member of row \"{other}\"")
            }
            Self::Ambiguous => "the connection is owned by processes under different sessions, or some under a session and some under none".into(),
            Self::Unresolved(why) => format!("the calling process could not be resolved: {why}"),
        }
    }

    pub fn status(&self) -> axum::http::StatusCode {
        use axum::http::StatusCode;
        match self {
            Self::SessionShared { .. } | Self::Ambiguous => StatusCode::CONFLICT,
            Self::Unresolved(_) => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::FORBIDDEN,
        }
    }
}

/// One row of the kernel's TCP connection table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Conn {
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub pid: u32,
}

/// The processes owning the client end of a connection whose client is
/// `client` and whose server is `server`.
///
/// Matched on both endpoints, so only the row whose local end is the client
/// counts: the server's half of the same connection reverses them. This
/// process is excluded outright, since it owns the server half and nothing it
/// does is a caller. Several owners remain where a socket was inherited across
/// a fork, which [`identify`] accepts only when they agree on the session.
pub fn owners(conns: &[Conn], client: SocketAddr, server: SocketAddr, own_pid: u32) -> Vec<u32> {
    let mut pids: Vec<u32> = conns.iter().filter(|c| c.local == client && c.remote == server && c.pid != own_pid).map(|c| c.pid).collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// When a process was created, for checking a parent link, or `None` where
/// that could not be read.
pub type CreatedAt<'a> = &'a dyn Fn(u32) -> Option<u64>;

/// The link check [`claude_ancestor`] needs on this platform: creation times
/// on Windows, which reuses an exited parent's pid, and none on macOS.
pub fn link_check() -> Option<CreatedAt<'static>> {
    if cfg!(windows) {
        Some(&crate::proc_env::created_at)
    } else {
        None
    }
}

/// `pid` and the processes above it, nearest first, walking parent links in
/// `table` up to and including the first live Claude Code process. Bounded
/// and cycle-safe; it ends early at a pid missing from the table and at a link
/// `created` refuses.
///
/// `created` checks each link where the platform needs it. Windows keeps a
/// process's parent pid after the parent exits and reuses the number, so an
/// orphan's link can name an unrelated process started later, a `claude.exe`
/// included. A parent created after its child is that case, and so is a link
/// whose times cannot be read, since then nothing rules it out: the walk stops
/// at either. macOS hands an orphan to launchd, so its links stay true and it
/// passes `None`.
pub fn ancestry(table: &[Proc], pid: u32, created: Option<CreatedAt>) -> Vec<u32> {
    let mut at = pid;
    let mut seen = Vec::new();
    while at != 0 && !seen.contains(&at) && seen.len() < 64 {
        let Some(proc) = table.iter().find(|p| p.pid == at) else { break };
        seen.push(at);
        if liveness::is_claude_image(&proc.image) {
            break;
        }
        if let Some(created) = created {
            match (created(proc.ppid), created(at)) {
                (Some(parent), Some(child)) if parent <= child => {}
                _ => break,
            }
        }
        at = proc.ppid;
    }
    seen
}

/// The nearest live Claude Code process at or above `pid`, by [`ancestry`],
/// so a stale link names no session.
pub fn claude_ancestor(table: &[Proc], pid: u32, created: Option<CreatedAt>) -> Option<u32> {
    let last = *ancestry(table, pid, created).last()?;
    table.iter().any(|p| p.pid == last && liveness::is_claude_image(&p.image)).then_some(last)
}

/// The pure decision: from the connection's owners to the one session that
/// called, or the reason there is none.
///
/// `session_of` asks the registry about a Claude Code pid, and `member_row`
/// asks the dashboard's membership store which row a pid is a member of.
pub fn identify(owners: &[u32], table: &[Proc], created: Option<CreatedAt>, session_of: &mut dyn FnMut(u32) -> CallerLookup, member_row: &dyn Fn(u32) -> Option<String>) -> Result<(u32, CallerSession), CallerRefusal> {
    let ancestors = owner_ancestors(owners, table, created)?;
    if ancestors.iter().all(Option::is_none) {
        return Err(CallerRefusal::NotInSession);
    }
    let mut agents: Vec<u32> = ancestors.iter().filter_map(|a| *a).collect();
    agents.sort_unstable();
    agents.dedup();
    let ([agent], false) = (agents.as_slice(), ancestors.iter().any(Option::is_none)) else {
        return Err(CallerRefusal::Ambiguous);
    };
    let session = match session_of(*agent) {
        CallerLookup::Found(s) => s,
        CallerLookup::Unregistered => return Err(CallerRefusal::SessionUnregistered),
        CallerLookup::Shared { sessions } => return Err(CallerRefusal::SessionShared { sessions }),
        CallerLookup::Unreadable => return Err(CallerRefusal::Unresolved("the session registry could not be read".into())),
    };
    match member_row(*agent) {
        Some(row) if row == session.row => Ok((*agent, session)),
        member_of => Err(CallerRefusal::NotMember { row: session.row, member_of }),
    }
}

/// Each owner's nearest live Claude Code ancestor by [`claude_ancestor`], in
/// owner order, or `Unresolved` where no process owns the client end. What
/// both [`identify`] and [`under_claude`] judge a caller from.
fn owner_ancestors(owners: &[u32], table: &[Proc], created: Option<CreatedAt>) -> Result<Vec<Option<u32>>, CallerRefusal> {
    if owners.is_empty() {
        return Err(CallerRefusal::Unresolved("no process on this machine owns the client end of the connection".into()));
    }
    Ok(owners.iter().map(|&p| claude_ancestor(table, p, created)).collect())
}

/// Whether any process owning the connection's client end runs under a live
/// Claude Code process. A weaker question than [`identify`]'s: it names no
/// session and asks no registry, so a headless `claude -p` counts.
pub fn under_claude(owners: &[u32], table: &[Proc], created: Option<CreatedAt>) -> Result<bool, CallerRefusal> {
    Ok(owner_ancestors(owners, table, created)?.iter().any(Option::is_some))
}

/// The processes owning the client end of a loopback request, and the process
/// table they are judged against. Blocking: it reads both tables and, on
/// macOS, runs `lsof`. The one prelude [`resolve`] and [`called_from_claude`]
/// share.
fn connection_owners(conn: LoopbackConn) -> Result<(Vec<u32>, Vec<Proc>), CallerRefusal> {
    if !conn.peer.ip().is_loopback() {
        return Err(CallerRefusal::NotLoopback);
    }
    let server = conn.local.ok_or_else(|| CallerRefusal::Unresolved("the server socket did not report its own address".into()))?;
    let conns = connections(conn.peer, server).map_err(CallerRefusal::Unresolved)?;
    let owners = owners(&conns, conn.peer, server, std::process::id());
    let table = liveness::process_table().ok_or_else(|| CallerRefusal::Unresolved("the process table could not be read".into()))?;
    Ok((owners, table))
}

/// [`under_claude`] for a loopback request. Blocking, like [`resolve`].
pub fn called_from_claude(conn: LoopbackConn) -> Result<bool, CallerRefusal> {
    let (owners, table) = connection_owners(conn)?;
    under_claude(&owners, &table, link_check())
}

/// Name the session that made a loopback request. Blocking: it reads the
/// process table and, on macOS, runs `lsof`, so it is called off the async
/// workers.
pub fn resolve(app: &AppHandle, conn: LoopbackConn, now: i64) -> Result<ResolvedSender, CallerRefusal> {
    let (owners, table) = connection_owners(conn)?;

    let (Some(registry), Some(chat_ids), Some(members), Some(cfg)) = (
        app.try_state::<crate::session_registry::SessionRegistry>(),
        app.try_state::<crate::chat_id_registry::ChatIdRegistry>(),
        app.try_state::<crate::membership::Members>(),
        app.try_state::<crate::config::ConfigState>(),
    ) else {
        return Err(CallerRefusal::Unresolved("the dashboard is still starting".into()));
    };
    let projects_root = cfg.snapshot().projects_root;
    let anchored = |sid: &str| chat_ids.anchored(sid);
    let mut session_of = |pid: u32| match registry.caller_session(pid, &anchored, projects_root.as_deref(), now) {
        // The 5 s cache can predate the record of a session that started
        // moments ago, and an absence here refuses the send, so it is asked
        // again on a fresh read before it counts.
        CallerLookup::Unregistered => {
            registry.invalidate();
            registry.caller_session(pid, &anchored, projects_root.as_deref(), now)
        }
        other => other,
    };
    let (_, session) = identify(&owners, &table, link_check(), &mut session_of, &|pid| members.row_of_pid(pid))?;
    Ok(ResolvedSender { project: session.row, session_name: session.name, session_id: session.session_id, resolved_via: ResolvedVia::KernelPid })
}

/// The connection table rows that could be the client end of `client`→`server`.
#[cfg(windows)]
fn connections(_client: SocketAddr, server: SocketAddr) -> Result<Vec<Conn>, String> {
    // The loopback server binds IPv4 only (`http_server::run`), so the IPv6
    // table has nothing to contribute.
    if !server.is_ipv4() {
        return Err("the loopback server is not on IPv4".into());
    }
    windows_tcp::table4()
}

#[cfg(target_os = "macos")]
fn connections(client: SocketAddr, _server: SocketAddr) -> Result<Vec<Conn>, String> {
    let mut cmd = std::process::Command::new("/usr/sbin/lsof");
    // `-a` ANDs the selectors; `-i TCP@host:port` matches either end, so the
    // server's half comes back too and `owners` drops it by direction.
    cmd.args(["-nP", "-a", &format!("-iTCP@{}:{}", client.ip(), client.port()), "-sTCP:ESTABLISHED", "-Fpn"]);
    let out = crate::subprocess::run(cmd, std::time::Duration::from_secs(3)).map_err(|f| f.describe("lsof", std::time::Duration::from_secs(3)))?;
    // lsof exits 1 when it matched nothing, which is an answer, not a failure.
    Ok(parse_lsof(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn connections(_client: SocketAddr, _server: SocketAddr) -> Result<Vec<Conn>, String> {
    Err("this platform has no connection-owner lookup".into())
}

/// `lsof -F pn` output as connection rows: a `p<pid>` line opens a process,
/// each following `n<local>-><remote>` line is one of its connections.
#[cfg(any(target_os = "macos", test))]
fn parse_lsof(text: &str) -> Vec<Conn> {
    let mut pid = None;
    let mut conns = Vec::new();
    for line in text.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.trim().parse::<u32>().ok();
        } else if let (Some(name), Some(pid)) = (line.strip_prefix('n'), pid) {
            let Some((local, remote)) = name.split_once("->") else { continue };
            if let (Ok(local), Ok(remote)) = (local.parse(), remote.parse()) {
                conns.push(Conn { local, remote, pid });
            }
        }
    }
    conns
}

#[cfg(windows)]
mod windows_tcp {
    use super::Conn;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    const AF_INET: u32 = 2;
    const TCP_TABLE_OWNER_PID_ALL: u32 = 5;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(table: *mut core::ffi::c_void, size: *mut u32, order: i32, af: u32, class: u32, reserved: u32) -> u32;
    }

    /// `MIB_TCPROW_OWNER_PID`. Addresses and ports are in network byte order
    /// in memory, the port in the low two bytes of its `DWORD`.
    #[repr(C)]
    struct Row {
        _state: u32,
        local_addr: u32,
        local_port: u32,
        remote_addr: u32,
        remote_port: u32,
        pid: u32,
    }

    fn addr(ip: u32, port: u32) -> SocketAddr {
        let p = port.to_ne_bytes();
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(ip.to_ne_bytes()), u16::from_be_bytes([p[0], p[1]])))
    }

    /// Every IPv4 TCP connection with its owning pid. Retried when the table
    /// grows between the size query and the read.
    pub fn table4() -> Result<Vec<Conn>, String> {
        for _ in 0..4 {
            let mut size = 0u32;
            // SAFETY: a null table with a size pointer is the documented size query.
            unsafe { GetExtendedTcpTable(core::ptr::null_mut(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0) };
            // u32 elements keep the buffer aligned for the DWORD fields.
            let mut buf = vec![0u32; (size as usize).div_ceil(4) + 1];
            let mut len = (buf.len() * 4) as u32;
            // SAFETY: `buf` holds `len` writable bytes, aligned to 4.
            let rc = unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut len, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0) };
            if rc == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if rc != 0 {
                return Err(format!("GetExtendedTcpTable failed with error {rc}"));
            }
            let count = buf[0] as usize;
            let room = (buf.len() - 1) * 4 / std::mem::size_of::<Row>();
            if count > room {
                return Err(format!("GetExtendedTcpTable reported {count} rows in room for {room}"));
            }
            // SAFETY: the table is `dwNumEntries` followed by `count` rows,
            // which fit in the buffer as just checked.
            let rows = unsafe { std::slice::from_raw_parts(buf.as_ptr().add(1).cast::<Row>(), count) };
            return Ok(rows.iter().map(|r| Conn { local: addr(r.local_addr, r.local_port), remote: addr(r.remote_addr, r.remote_port), pid: r.pid }).collect());
        }
        Err("the TCP table kept growing while it was read".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn proc(pid: u32, ppid: u32, image: &str) -> Proc {
        Proc { pid, ppid, image: image.into() }
    }

    fn found(row: &str) -> CallerLookup {
        CallerLookup::Found(CallerSession { row: row.into(), name: Some("shepherd-4c".into()), session_id: Some("sid".into()) })
    }

    /// A shell under claude under a terminal; python under the shell is the caller.
    fn table() -> Vec<Proc> {
        vec![proc(1, 0, "WindowsTerminal.exe"), proc(10, 1, "claude.exe"), proc(20, 10, "bash.exe"), proc(30, 20, "python.exe"), proc(40, 1, "python.exe"), proc(50, 1, "claude.exe"), proc(60, 50, "python.exe")]
    }

    #[test]
    fn owners_keep_only_the_client_end_and_never_this_process() {
        let client = sa("127.0.0.1:59736");
        let server = sa("127.0.0.1:9077");
        let conns = [
            Conn { local: client, remote: server, pid: 30 },
            // The server half of the same connection, owned by this process.
            Conn { local: server, remote: client, pid: 999 },
            // Same port pair to another host is not this connection.
            Conn { local: sa("10.0.0.2:59736"), remote: sa("10.0.0.9:9077"), pid: 77 },
            // A row this process owns at the client end is still excluded.
            Conn { local: client, remote: server, pid: 999 },
            // An inherited duplicate is reported once.
            Conn { local: client, remote: server, pid: 30 },
        ];
        assert_eq!(owners(&conns, client, server, 999), vec![30]);
    }

    /// An agent's helper is under a session, the picker run from a terminal
    /// is not, and one session-owned owner among several is enough.
    #[test]
    fn under_claude_asks_only_whether_a_session_is_above_the_caller() {
        assert_eq!(under_claude(&[30], &table(), None), Ok(true));
        assert_eq!(under_claude(&[40], &table(), None), Ok(false));
        assert_eq!(under_claude(&[40, 60], &table(), None), Ok(true));
        assert!(under_claude(&[], &table(), None).is_err());
    }

    #[test]
    fn the_walk_finds_the_nearest_claude_and_survives_a_cycle() {
        assert_eq!(claude_ancestor(&table(), 30, None), Some(10));
        assert_eq!(claude_ancestor(&table(), 10, None), Some(10), "a claude process calling directly is its own session");
        assert_eq!(claude_ancestor(&table(), 40, None), None);
        let cyclic = vec![proc(5, 6, "bash"), proc(6, 5, "bash")];
        assert_eq!(claude_ancestor(&cyclic, 5, None), None);
        assert_eq!(claude_ancestor(&table(), 4242, None), None, "a pid missing from the table resolves to nothing");
    }

    /// An orphan whose dead parent's pid now belongs to a claude.exe started
    /// after it: the link is stale, so no session is named.
    #[test]
    fn a_parent_created_after_its_child_ends_the_walk() {
        // 30 (python) -> 20 (bash) -> 10 (claude). Times in order: claude 1, bash 2, python 3.
        let ordered = |pid: u32| match pid { 10 => Some(1), 20 => Some(2), 30 => Some(3), _ => None };
        assert_eq!(claude_ancestor(&table(), 30, Some(&ordered)), Some(10));
        // The bash died and its pid 20 was reused by a claude.exe created at 9.
        let reused = vec![proc(30, 20, "python.exe"), proc(20, 1, "claude.exe")];
        let times = |pid: u32| match pid { 30 => Some(3), 20 => Some(9), _ => None };
        assert_eq!(claude_ancestor(&reused, 30, Some(&times)), None);
        assert_eq!(claude_ancestor(&reused, 30, None), Some(20), "without the check the stale link names a session");
        // A link whose times cannot be read is not trusted either.
        let unknown = |pid: u32| (pid == 30).then_some(3);
        assert_eq!(claude_ancestor(&table(), 30, Some(&unknown)), None);
    }

    fn decide(owners: &[u32], lookup: CallerLookup, member: Option<&str>) -> Result<(u32, CallerSession), CallerRefusal> {
        let mut lookup = Some(lookup);
        let member = member.map(str::to_string);
        identify(owners, &table(), None, &mut |_| lookup.take().expect("the registry is asked once"), &|_| member.clone())
    }

    #[test]
    fn a_caller_under_a_member_session_is_named() {
        let (pid, s) = decide(&[30], found("shepherd"), Some("shepherd")).unwrap();
        assert_eq!((pid, s.row.as_str()), (10, "shepherd"));
    }

    #[test]
    fn each_refusal_has_its_own_reason() {
        assert_eq!(decide(&[], found("x"), Some("x")).unwrap_err().slug(), "caller_unresolved");
        assert_eq!(decide(&[40], found("x"), Some("x")).unwrap_err(), CallerRefusal::NotInSession);
        assert_eq!(decide(&[30, 60], found("x"), Some("x")).unwrap_err(), CallerRefusal::Ambiguous, "two sessions own one socket");
        assert_eq!(decide(&[30, 40], found("x"), Some("x")).unwrap_err(), CallerRefusal::Ambiguous, "a session and none");
        assert_eq!(decide(&[30], CallerLookup::Unregistered, Some("x")).unwrap_err(), CallerRefusal::SessionUnregistered);
        assert_eq!(decide(&[30], CallerLookup::Shared { sessions: 2 }, Some("x")).unwrap_err(), CallerRefusal::SessionShared { sessions: 2 });
        assert_eq!(decide(&[30], CallerLookup::Unreadable, Some("x")).unwrap_err().slug(), "caller_unresolved");
        assert_eq!(decide(&[30], found("x"), None).unwrap_err(), CallerRefusal::NotMember { row: "x".into(), member_of: None });
        assert_eq!(decide(&[30], found("x"), Some("y")).unwrap_err(), CallerRefusal::NotMember { row: "x".into(), member_of: Some("y".into()) });
    }

    #[test]
    fn two_owners_under_one_session_are_one_caller() {
        // A forked child holding the inherited socket, both under claude 10.
        let mut t = table();
        t.push(proc(31, 30, "python.exe"));
        let mut lookup = Some(found("s"));
        let got = identify(&[30, 31], &t, None, &mut |_| lookup.take().unwrap(), &|_| Some("s".into()));
        assert_eq!(got.unwrap().0, 10);
    }

    #[test]
    fn refusal_slugs_are_distinct() {
        let all = [
            CallerRefusal::NotLoopback,
            CallerRefusal::NotInSession,
            CallerRefusal::SessionUnregistered,
            CallerRefusal::SessionShared { sessions: 2 },
            CallerRefusal::NotMember { row: "r".into(), member_of: None },
            CallerRefusal::Ambiguous,
            CallerRefusal::Unresolved(String::new()),
        ];
        let mut slugs: Vec<_> = all.iter().map(CallerRefusal::slug).collect();
        slugs.sort_unstable();
        slugs.dedup();
        assert_eq!(slugs.len(), all.len());
    }

    #[test]
    fn lsof_output_parses_into_rows_per_process() {
        // The shape `lsof -Fpn` printed on macOS 2026-11-29, `f` lines included.
        let text = "p3679\nf3\nn127.0.0.1:59736->127.0.0.1:9077\np43788\nf10\nn127.0.0.1:9077->127.0.0.1:59736\nn*:9077\n";
        let conns = parse_lsof(text);
        assert_eq!(conns.len(), 2, "a listening socket has no `->` and is skipped");
        assert_eq!(owners(&conns, sa("127.0.0.1:59736"), sa("127.0.0.1:9077"), 43788), vec![3679]);
    }

    #[test]
    fn an_unknown_resolution_method_parses_and_is_not_trusted() {
        let s: ResolvedSender = serde_json::from_str(r#"{"project":"p","resolved_via":"telepathy"}"#).unwrap();
        assert!(!s.is_kernel_resolved());
        assert!(!s.resolves("p"));
    }

    #[test]
    fn a_resolution_resolves_only_its_own_sender_name() {
        let s = ResolvedSender { project: "a".into(), session_name: None, session_id: None, resolved_via: ResolvedVia::KernelPid };
        assert!(s.resolves("a"));
        assert!(!s.resolves("b"));
    }

    /// The platform lookup against the real kernel table: a connection this
    /// process opens to itself is listed with this process as the client
    /// end's owner, with addresses and port byte order read right.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn the_kernel_table_names_the_owner_of_a_live_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(server).unwrap();
        let _accepted = listener.accept().unwrap();
        let client_addr = client.local_addr().unwrap();
        let conns = connections(client_addr, server).unwrap();
        let own = std::process::id();
        assert!(conns.contains(&Conn { local: client_addr, remote: server, pid: own }), "client end missing from {} rows", conns.len());
        assert!(owners(&conns, client_addr, server, own).is_empty(), "this process is never its own caller");
        assert_eq!(owners(&conns, client_addr, server, 0), vec![own]);
    }
}
