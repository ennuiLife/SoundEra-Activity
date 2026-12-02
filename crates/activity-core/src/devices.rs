//! A user's own devices and what they hand each other. In memory, like presence: a device is online while it keeps asking.
//! Only the signed-in user ever sees or reaches their devices; the service passes commands on and keeps nothing.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A device that has not been heard of for this long is gone (a waiting inbox request lasts at most `MAX_WAIT_SECS`).
pub const DEVICE_TTL_MS: u64 = 40_000;
/// A command nobody picked up is dropped after this long.
pub const COMMAND_TTL_MS: u64 = 30_000;
/// The longest an inbox request waits.
pub const MAX_WAIT_SECS: u64 = 25;
pub const MAX_DEVICES: usize = 10;
pub const MAX_SONGS: usize = 200;
const MAX_TEXT: usize = 300;
const MAX_NAME: usize = 40;
const MAX_TIME_MS: u64 = 10 * 24 * 3600 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Computer,
    Phone,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowOn {
    pub title: String,
    #[serde(default)]
    pub artist: String,
    pub playing: bool,
    /// Can it be handed to another device (a song of the server, not a file of that device)?
    #[serde(default = "yes")]
    pub movable: bool,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// What the user called it; empty means the clients name it by its kind.
    #[serde(default)]
    pub name: String,
    pub kind: DeviceKind,
    #[serde(default)]
    pub now: Option<NowOn>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    #[serde(flatten)]
    pub info: DeviceInfo,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Song {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub cover_art: Option<String>,
    #[serde(default)]
    pub suffix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Command {
    /// "Play this": `from` is the sending device's id.
    Play { from: String, songs: Vec<Song>, index: usize, position_ms: u64, playing: bool },
    /// "Send me what you play."
    Pull { from: String },
}

/// A device id is made by the client: letters, digits and dashes.
pub fn good_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn good_text(text: &str, max: usize) -> bool {
    text.chars().count() <= max && !text.chars().any(|c| c.is_control())
}

impl DeviceInfo {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !good_text(&self.name, MAX_NAME) {
            return Err("a bad device name");
        }
        if self.now.as_ref().is_some_and(|n| !good_text(&n.title, MAX_TEXT) || !good_text(&n.artist, MAX_TEXT)) {
            return Err("a bad text");
        }
        Ok(())
    }
}

impl Command {
    pub fn from(&self) -> &str {
        match self {
            Command::Play { from, .. } | Command::Pull { from } => from,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !good_id(self.from()) {
            return Err("a bad sender");
        }
        let Command::Play { songs, index, position_ms, .. } = self else { return Ok(()) };
        if songs.is_empty() || songs.len() > MAX_SONGS || *index >= songs.len() {
            return Err("a bad queue");
        }
        if *position_ms > MAX_TIME_MS {
            return Err("a time is out of range");
        }
        for s in songs {
            let texts = [&s.id, &s.title, &s.artist, &s.album].into_iter().chain(s.cover_art.iter()).chain(s.suffix.iter());
            if s.id.is_empty() || texts.into_iter().any(|t| !good_text(t, MAX_TEXT)) {
                return Err("a bad song");
            }
        }
        Ok(())
    }
}

struct Slot {
    info: DeviceInfo,
    seen_ms: u64,
    waiting: Option<(Command, u64)>,
    /// The number of the newest request waiting for this device; an older one stops waiting.
    turn: u64,
}

#[derive(Default)]
pub struct DeviceBoard {
    users: HashMap<String, HashMap<String, Slot>>,
}

impl DeviceBoard {
    fn prune(&mut self, now_ms: u64) {
        self.users.retain(|_, devices| {
            devices.retain(|_, d| now_ms.saturating_sub(d.seen_ms) < DEVICE_TTL_MS);
            !devices.is_empty()
        });
    }

    /// Tells about a device (or that it is still there).
    pub fn put(&mut self, user: &str, id: &str, info: DeviceInfo, now_ms: u64) -> Result<(), &'static str> {
        self.prune(now_ms);
        let devices = self.users.entry(user.to_string()).or_default();
        if let Some(d) = devices.get_mut(id) {
            d.info = info;
            d.seen_ms = now_ms;
        } else {
            if devices.len() >= MAX_DEVICES {
                return Err("too many devices");
            }
            devices.insert(id.to_string(), Slot { info, seen_ms: now_ms, waiting: None, turn: 0 });
        }
        Ok(())
    }

    pub fn remove(&mut self, user: &str, id: &str) {
        if let Some(devices) = self.users.get_mut(user) {
            devices.remove(id);
        }
    }

    /// The user's online devices, by id.
    pub fn list(&mut self, user: &str, now_ms: u64) -> Vec<Device> {
        self.prune(now_ms);
        let mut list: Vec<Device> = self.users.get(user).map(|d| d.iter().map(|(id, s)| Device { id: id.clone(), info: s.info.clone() }).collect()).unwrap_or_default();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// Leaves a command for one of the user's devices (a newer one replaces it). False when that device is not online.
    pub fn send(&mut self, user: &str, to: &str, command: Command, now_ms: u64) -> bool {
        self.prune(now_ms);
        match self.users.get_mut(user).and_then(|d| d.get_mut(to)) {
            Some(slot) => {
                slot.waiting = Some((command, now_ms));
                true
            }
            None => false,
        }
    }

    /// A new request starts waiting for a device: any older one is over (its app has given it up, and must not take what
    /// is meant for the new one). `None` when the device is not known (it has to tell about itself first).
    pub fn begin_wait(&mut self, user: &str, id: &str, now_ms: u64) -> Option<u64> {
        self.prune(now_ms);
        let slot = self.users.get_mut(user)?.get_mut(id)?;
        slot.seen_ms = now_ms;
        slot.turn += 1;
        Some(slot.turn)
    }

    /// Picks up what waits for a device, once, for the request that has `turn`. `Err` when a newer request took over,
    /// `None` when the device is not known.
    pub fn take(&mut self, user: &str, id: &str, turn: u64, now_ms: u64) -> Option<Result<Option<Command>, ()>> {
        self.prune(now_ms);
        let slot = self.users.get_mut(user)?.get_mut(id)?;
        if slot.turn != turn {
            return Some(Err(()));
        }
        slot.seen_ms = now_ms;
        Some(Ok(slot.waiting.take().filter(|(_, at)| now_ms.saturating_sub(*at) < COMMAND_TTL_MS).map(|(c, _)| c)))
    }

    /// Is something still waiting to be picked up by a device? `None` when the device is gone (and what waited with it).
    pub fn pending(&self, user: &str, id: &str) -> Option<bool> {
        self.users.get(user).and_then(|d| d.get(id)).map(|s| s.waiting.is_some())
    }

    /// Takes back what was not picked up.
    pub fn withdraw(&mut self, user: &str, id: &str) {
        if let Some(slot) = self.users.get_mut(user).and_then(|d| d.get_mut(id)) {
            slot.waiting = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn computer() -> DeviceInfo {
        DeviceInfo { name: String::new(), kind: DeviceKind::Computer, now: None }
    }

    fn pull() -> Command {
        Command::Pull { from: "phone-0001".into() }
    }

    fn wait(b: &mut DeviceBoard, user: &str, id: &str, now: u64) -> Option<Option<Command>> {
        let turn = b.begin_wait(user, id, now)?;
        b.take(user, id, turn, now)?.ok()
    }

    #[test]
    fn a_command_reaches_only_the_users_own_online_device_once() {
        let mut b = DeviceBoard::default();
        b.put("alice", "desk-0001", computer(), 0).unwrap();
        assert!(!b.send("bob", "desk-0001", pull(), 1), "another user cannot reach it");
        assert!(b.list("bob", 1).is_empty());
        assert!(b.send("alice", "desk-0001", pull(), 1));
        assert_eq!(b.pending("alice", "desk-0001"), Some(true));
        assert_eq!(wait(&mut b, "alice", "desk-0001", 2), Some(Some(pull())));
        assert_eq!(b.pending("alice", "desk-0001"), Some(false));
        assert_eq!(wait(&mut b, "alice", "desk-0001", 3), Some(None));
    }

    #[test]
    fn only_the_newest_request_picks_up() {
        let mut b = DeviceBoard::default();
        b.put("alice", "desk-0001", computer(), 0).unwrap();
        let old = b.begin_wait("alice", "desk-0001", 0).unwrap();
        let new = b.begin_wait("alice", "desk-0001", 0).unwrap();
        b.send("alice", "desk-0001", pull(), 0);
        assert_eq!(b.take("alice", "desk-0001", old, 1), Some(Err(())));
        assert_eq!(b.take("alice", "desk-0001", new, 1), Some(Ok(Some(pull()))));
    }

    #[test]
    fn silent_devices_and_old_commands_go_away() {
        let mut b = DeviceBoard::default();
        b.put("alice", "desk-0001", computer(), 0).unwrap();
        b.send("alice", "desk-0001", pull(), 0);
        b.put("alice", "desk-0001", computer(), COMMAND_TTL_MS).unwrap();
        assert_eq!(wait(&mut b, "alice", "desk-0001", COMMAND_TTL_MS), Some(None));
        assert!(b.list("alice", COMMAND_TTL_MS + DEVICE_TTL_MS).is_empty());
        assert_eq!(wait(&mut b, "alice", "desk-0001", COMMAND_TTL_MS + DEVICE_TTL_MS), None);
    }

    #[test]
    fn devices_and_queues_are_limited() {
        let mut b = DeviceBoard::default();
        for i in 0..MAX_DEVICES {
            b.put("alice", &format!("device-{i:02}"), computer(), 0).unwrap();
        }
        assert!(b.put("alice", "device-xx", computer(), 0).is_err());
        let song = Song { id: "s1".into(), title: "One".into(), artist: String::new(), album: String::new(), duration: 1, cover_art: None, suffix: None };
        let play = |songs: Vec<Song>, index| Command::Play { from: "phone-0001".into(), songs, index, position_ms: 0, playing: true };
        assert!(play(vec![song.clone()], 0).validate().is_ok());
        assert!(play(vec![song.clone()], 1).validate().is_err());
        assert!(play(Vec::new(), 0).validate().is_err());
        assert!(play(vec![song; MAX_SONGS + 1], 0).validate().is_err());
        assert!(!good_id("short") && !good_id("has space 1") && good_id("abc12345-def"));
    }
}
