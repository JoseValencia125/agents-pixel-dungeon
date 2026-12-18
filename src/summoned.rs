//! The rooms this app opened: a Herdr workspace made for an agent it
//! summoned. Once that agent leaves and only its shell is left, the
//! workspace is closed, so they do not pile up (Herdr restores every one of
//! them, shell included, each time its server starts). A workspace somebody
//! else opened is never in this list, and one that grew a second pane or tab
//! has become the user's own: it is forgotten, not closed.
//!
//! The list is kept in a file beside the settings, so a room opened before a
//! relaunch is still closed after it.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// How long the agent must be gone before its room is looked at: a restart
/// leaves the pane at its shell for a moment, and somebody who quit the
/// agent to type a command there needs time to start it.
pub const GRACE: Duration = Duration::from_secs(60);
/// The wait between two looks at a room that could not be closed yet.
pub const RETRY: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Room {
    pub session: String,
    pub workspace: String,
    pub pane: String,
    #[serde(default)]
    pub label: String,
    #[serde(skip)]
    gone: Option<Instant>,
    #[serde(skip)]
    next_look: Option<Instant>,
}

/// What to do with a room whose agent has been gone for a while.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// One pane, one tab, a shell and nothing else in it.
    Close,
    /// Something still runs there: look again later.
    Wait,
    /// It has more panes or tabs now: the user's own, no longer tracked.
    Forget,
}

pub fn is_shell(name: &str) -> bool {
    let name = name.trim_start_matches('-');
    let name = name.rsplit('/').next().unwrap_or(name);
    ["zsh", "bash", "fish", "sh", "nu", "pwsh", "powershell", "cmd.exe"].contains(&name)
}

/// `processes` are the names in the pane's foreground, as Herdr lists them.
pub fn verdict(panes: u64, tabs: u64, processes: &[String]) -> Verdict {
    if panes != 1 || tabs != 1 { return Verdict::Forget; }
    if processes.len() == 1 && is_shell(&processes[0]) { Verdict::Close } else { Verdict::Wait }
}

#[derive(Default)]
pub struct Rooms {
    path: Option<PathBuf>,
    rooms: Vec<Room>,
}

impl Rooms {
    pub fn load(path: PathBuf) -> Rooms {
        let rooms = std::fs::read(&path).ok().and_then(|d| serde_json::from_slice::<Vec<Room>>(&d).ok()).unwrap_or_default();
        Rooms { path: Some(path), rooms }
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() { let _ = std::fs::create_dir_all(dir); }
        if let Ok(text) = serde_json::to_string_pretty(&self.rooms) { let _ = std::fs::write(path, text); }
    }

    pub fn add(&mut self, session: &str, workspace: &str, pane: &str, label: &str) {
        self.rooms.retain(|r| !(r.session == session && r.workspace == workspace));
        self.rooms.push(Room { session: session.into(), workspace: workspace.into(), pane: pane.into(), label: label.into(), gone: None, next_look: None });
        self.save();
    }

    pub fn forget(&mut self, session: &str, workspace: &str) {
        let before = self.rooms.len();
        self.rooms.retain(|r| !(r.session == session && r.workspace == workspace));
        if self.rooms.len() != before { self.save(); }
    }

    /// The rooms of `session` to look at now: their agent (a pane in
    /// `live`) has been gone for GRACE, and the last look was RETRY ago.
    pub fn due(&mut self, session: &str, live: &[&str], now: Instant) -> Vec<Room> {
        let mut due = vec![];
        for room in self.rooms.iter_mut().filter(|r| r.session == session) {
            if live.contains(&room.pane.as_str()) { room.gone = None; room.next_look = None; continue; }
            let gone = *room.gone.get_or_insert(now);
            if now.duration_since(gone) < GRACE { continue; }
            if room.next_look.is_some_and(|t| now < t) { continue; }
            room.next_look = Some(now + RETRY);
            due.push(room.clone());
        }
        due
    }

    #[cfg(test)]
    pub fn len(&self) -> usize { self.rooms.len() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> { list.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn only_a_lone_shell_is_closed() {
        assert_eq!(verdict(1, 1, &names(&["zsh"])), Verdict::Close);
        assert_eq!(verdict(1, 1, &names(&["-zsh"])), Verdict::Close);
        assert_eq!(verdict(1, 1, &names(&["/bin/bash"])), Verdict::Close);
        // The agent, or anything the user started in the shell, keeps it.
        assert_eq!(verdict(1, 1, &names(&["claude"])), Verdict::Wait);
        assert_eq!(verdict(1, 1, &names(&["caffeinate", "claude"])), Verdict::Wait);
        assert_eq!(verdict(1, 1, &names(&["zsh", "vim"])), Verdict::Wait);
        // Herdr did not say what runs there: not known to be empty.
        assert_eq!(verdict(1, 1, &[]), Verdict::Wait);
    }

    #[test]
    fn a_room_the_user_grew_is_theirs() {
        assert_eq!(verdict(2, 1, &names(&["zsh"])), Verdict::Forget);
        assert_eq!(verdict(1, 2, &names(&["zsh"])), Verdict::Forget);
    }

    #[test]
    fn a_room_is_due_after_the_grace_and_then_every_retry() {
        let mut rooms = Rooms::default();
        rooms.add("default", "w1", "w1:p1", "demo");
        rooms.add("other", "w2", "w2:p1", "demo");
        let start = Instant::now();
        // Its agent is there: nothing to look at, however long.
        assert!(rooms.due("default", &["w1:p1"], start).is_empty());
        assert!(rooms.due("default", &["w1:p1"], start + GRACE * 3).is_empty());
        // Gone: the grace runs from the first refresh without it.
        let left = start + GRACE * 3;
        assert!(rooms.due("default", &[], left).is_empty());
        assert!(rooms.due("default", &[], left + GRACE - Duration::from_secs(1)).is_empty());
        let due = rooms.due("default", &[], left + GRACE);
        assert_eq!(due.iter().map(|r| r.workspace.as_str()).collect::<Vec<_>>(), ["w1"]);
        // Looked at a moment ago: not again until RETRY has passed.
        assert!(rooms.due("default", &[], left + GRACE + Duration::from_secs(1)).is_empty());
        assert_eq!(rooms.due("default", &[], left + GRACE + RETRY).len(), 1);
        // Back (a restart in the same pane): the grace starts over.
        assert!(rooms.due("default", &["w1:p1"], left + GRACE * 2).is_empty());
        assert!(rooms.due("default", &[], left + GRACE * 2 + Duration::from_secs(1)).is_empty());
        // The other session's room was never this session's to judge.
        assert_eq!(rooms.len(), 2);
    }

    #[test]
    fn the_list_survives_a_relaunch() {
        let dir = std::env::temp_dir().join(format!("apd-rooms-{}-{:?}", std::process::id(), std::thread::current().id()));
        let path = dir.join("rooms.json");
        let mut rooms = Rooms::load(path.clone());
        rooms.add("default", "w1", "w1:p1", "demo");
        rooms.add("default", "w2", "w2:p1", "demo");
        rooms.forget("default", "w1");
        let again = Rooms::load(path);
        assert_eq!(again.rooms.iter().map(|r| r.workspace.as_str()).collect::<Vec<_>>(), ["w2"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
