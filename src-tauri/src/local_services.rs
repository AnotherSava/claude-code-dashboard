//! Programs on this machine that are not Claude Code sessions and may deliver a
//! message to one project's session through `POST /api/session/notify`: a bot
//! that wants the session which wrote its code to look at a failure, say.
//!
//! The user registers each one by hand in `local_services.json` in the app data
//! directory, as `{"services": {"<label>": {"dir": "<project dir>"}}}`. The
//! dashboard then mints that service its own token, in
//! `local_services/<label>.token` beside it, which the service reads and sends
//! as a bearer token. Setting `"revoked": true` on the entry, or removing it,
//! deletes the token file, and every later request carrying that token is
//! refused; deleting the token file alone mints a fresh one. A label outside
//! `[A-Za-z0-9._-]`, longer than 64 characters or starting with a dot gets no
//! token.
//!
//! Registration is a file the user edits rather than a route because a route
//! any local process could call would let that process register itself for any
//! directory, and the one limit a service has, reaching only the session of the
//! directory it was registered for, would mean nothing. What a token proves is
//! narrower than it looks, and the envelope says so: any process running as
//! this OS user can read the token file, so it tells a registered program from
//! a web page or a typo, never from other software of the same user.
//!
//! The registry is re-read on every request, so a revocation holds from the
//! next request on, and every [`RECONCILE_MS`] by a worker, so a newly
//! registered service finds its token file without waiting for a request.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Deserialize;
use tauri::{AppHandle, Manager};

/// The registry the user edits, in the app data directory.
const FILE_NAME: &str = "local_services.json";

/// The directory beside it holding one `<label>.token` per active service.
const TOKEN_DIR: &str = "local_services";

/// How often the worker mints tokens for new entries and removes revoked ones.
const RECONCILE_MS: u64 = 3_000;

const TOKEN_EXT: &str = "token";

#[derive(Debug, Default, Deserialize)]
struct Registry {
    #[serde(default)]
    services: BTreeMap<String, Entry>,
}

#[derive(Debug, Clone, Deserialize)]
struct Entry {
    dir: String,
    #[serde(default)]
    revoked: bool,
}

/// A registered, unrevoked service, as a request carrying its token is
/// answered for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub label: String,
    /// The project directory whose session this service may reach, and no
    /// other.
    pub dir: PathBuf,
}

/// Whether `label` may name a service: it becomes a file name and is written
/// into the envelope's header, so it is held to characters that are safe in
/// both.
pub fn valid_label(label: &str) -> bool {
    !label.is_empty() && label.len() <= 64 && label.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) && !label.starts_with('.')
}

/// What one reconcile pass has to do, given the registry and the labels that
/// hold a token file now.
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    active: Vec<Service>,
    mint: Vec<String>,
    remove: Vec<String>,
    invalid: Vec<String>,
}

fn plan(registry: &Registry, tokens: &BTreeSet<String>) -> Plan {
    let mut out = Plan::default();
    for (label, entry) in &registry.services {
        if !valid_label(label) {
            out.invalid.push(label.clone());
            continue;
        }
        if entry.revoked {
            continue;
        }
        out.active.push(Service { label: label.clone(), dir: PathBuf::from(entry.dir.trim()) });
        if !tokens.contains(label) {
            out.mint.push(label.clone());
        }
    }
    out.remove = tokens.iter().filter(|t| !out.active.iter().any(|s| &s.label == *t)).cloned().collect();
    out
}

pub struct LocalServices {
    registry: PathBuf,
    tokens: PathBuf,
    /// Held across a whole pass, so the worker and a request never mint two
    /// tokens for one label. Also holds the labels already warned about as
    /// invalid, so a bad entry is logged once rather than every pass.
    pass: Mutex<BTreeSet<String>>,
}

impl LocalServices {
    pub fn new(app_data: &Path) -> Self {
        Self { registry: app_data.join(FILE_NAME), tokens: app_data.join(TOKEN_DIR), pass: Mutex::new(BTreeSet::new()) }
    }

    fn token_path(&self, label: &str) -> PathBuf {
        self.tokens.join(format!("{label}.{TOKEN_EXT}"))
    }

    fn token_labels(&self) -> BTreeSet<String> {
        let Ok(entries) = std::fs::read_dir(&self.tokens) else { return BTreeSet::new() };
        entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == TOKEN_EXT))
            .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(str::to_string))
            .collect()
    }

    /// Bring the token files in line with the registry and answer the active
    /// services. A missing registry is no services, so every token file goes.
    pub fn reconcile(&self) -> Vec<Service> {
        let mut warned = self.pass.lock().unwrap_or_else(|e| e.into_inner());
        let registry: Registry = crate::json_store::load(&self.registry, "local service registry");
        let plan = plan(&registry, &self.token_labels());
        for label in &plan.invalid {
            if warned.insert(label.clone()) {
                tracing::warn!(label = %label, decision = "local_service", outcome = "invalid_label", "a local service label must be 1-64 of [A-Za-z0-9._-] and not start with a dot; it gets no token");
            }
        }
        for label in &plan.remove {
            match std::fs::remove_file(self.token_path(label)) {
                Ok(()) => tracing::info!(label = %label, decision = "local_service", outcome = "token_removed", "a local service was revoked or unregistered; its token no longer authenticates"),
                Err(e) => tracing::warn!(label = %label, decision = "local_service", outcome = "remove_failed", error = %e, "could not delete a revoked local service's token file"),
            }
        }
        for label in &plan.mint {
            match self.mint(label) {
                Ok(()) => tracing::info!(label = %label, decision = "local_service", outcome = "token_minted", "minted a token for a registered local service"),
                Err(e) => tracing::warn!(label = %label, decision = "local_service", outcome = "mint_failed", error = %e, "could not mint a local service token"),
            }
        }
        plan.active
    }

    fn mint(&self, label: &str) -> Result<(), String> {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::create_dir_all(&self.tokens).map_err(|e| e.to_string())?;
        let path = self.token_path(label);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, format!("{token}\n")).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }

    /// The active service whose token is `presented`, after a reconcile so a
    /// revocation written a moment ago already holds.
    pub fn authenticate(&self, presented: &str) -> Option<Service> {
        let presented = presented.trim();
        if presented.is_empty() {
            return None;
        }
        self.reconcile().into_iter().find(|s| {
            std::fs::read_to_string(self.token_path(&s.label)).is_ok_and(|t| crate::sync::tokens_match(presented.as_bytes(), t.trim().as_bytes()))
        })
    }
}

/// Whether two paths name one directory, compared canonically where both
/// resolve (on Windows that settles case and separators) and as written where
/// either does not.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(canon_a), Ok(canon_b)) => canon_a == canon_b,
        _ => a == b,
    }
}

/// Start the worker that keeps token files in line with the registry.
pub fn spawn(app: AppHandle) {
    std::thread::Builder::new()
        .name("local-services".into())
        .spawn(move || loop {
            if let Some(services) = app.try_state::<LocalServices>() {
                services.reconcile();
            }
            std::thread::sleep(std::time::Duration::from_millis(RECONCILE_MS));
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(entries: &[(&str, &str, bool)]) -> Registry {
        Registry { services: entries.iter().map(|(l, d, r)| (l.to_string(), Entry { dir: d.to_string(), revoked: *r })).collect() }
    }

    fn labels(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_new_entry_is_minted_and_an_existing_token_is_kept() {
        let p = plan(&registry(&[("bot", "D:/p/a", false), ("old", "D:/p/b", false)]), &labels(&["old"]));
        assert_eq!(p.mint, vec!["bot".to_string()]);
        assert!(p.remove.is_empty());
        assert_eq!(p.active.len(), 2);
    }

    #[test]
    fn a_revoked_or_removed_entry_loses_its_token() {
        let p = plan(&registry(&[("bot", "D:/p/a", true)]), &labels(&["bot", "gone"]));
        assert!(p.active.is_empty());
        assert!(p.mint.is_empty());
        assert_eq!(p.remove, vec!["bot".to_string(), "gone".to_string()]);
    }

    #[test]
    fn an_invalid_label_gets_no_token() {
        let p = plan(&registry(&[("../x", "D:/p/a", false)]), &labels(&[]));
        assert_eq!(p.invalid, vec!["../x".to_string()]);
        assert!(p.active.is_empty() && p.mint.is_empty());
    }

    #[test]
    fn labels_are_held_to_file_and_header_safe_characters() {
        assert!(valid_label("isekai-bot"));
        assert!(valid_label("svc_1.2"));
        assert!(!valid_label(""));
        assert!(!valid_label(".hidden"));
        assert!(!valid_label("a b"));
        assert!(!valid_label("a\"b"));
        assert!(!valid_label(&"x".repeat(65)));
    }

    #[test]
    fn minting_authenticating_and_revoking_round_trip() {
        let dir = std::env::temp_dir().join(format!("ccdash-local-services-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = LocalServices::new(&dir);
        std::fs::write(dir.join(FILE_NAME), r#"{"services": {"bot": {"dir": "D:/p/a"}, "other": {"dir": "D:/p/b"}}}"#).unwrap();
        services.reconcile();
        let token = std::fs::read_to_string(dir.join(TOKEN_DIR).join("bot.token")).unwrap();
        let other = std::fs::read_to_string(dir.join(TOKEN_DIR).join("other.token")).unwrap();
        assert_eq!(token.trim().len(), 64);
        assert_ne!(token, other);
        assert_eq!(services.authenticate(&token).map(|s| s.label), Some("bot".to_string()));
        assert_eq!(services.authenticate("not-a-token"), None);
        std::fs::write(dir.join(FILE_NAME), r#"{"services": {"bot": {"dir": "D:/p/a", "revoked": true}, "other": {"dir": "D:/p/b"}}}"#).unwrap();
        assert_eq!(services.authenticate(&token), None);
        assert!(!dir.join(TOKEN_DIR).join("bot.token").exists());
        assert_eq!(services.authenticate(&other).map(|s| s.label), Some("other".to_string()));
        std::fs::remove_dir_all(&dir).ok();
    }
}
