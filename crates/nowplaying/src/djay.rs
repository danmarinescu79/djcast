//! Now playing for Algoriddim djay Pro.
//!
//! djay keeps its library in a YapDatabase (SQLite: `MediaLibrary.db`, table `database2`, one
//! serialized object per row). Its play history (collection `historySessionItems`) gets a new
//! item the moment a track becomes audible: starting a deck with its fader down adds nothing,
//! raising the fader does (checked with djay Pro 6 on Windows, a DDJ-1000 and the Windows
//! "Two Decks" layout). So the newest item is the track on air, with no controller needed.
//!
//! The objects use Algoriddim's own binary format ("TSAF"): every value comes before its key,
//! which is `0x08` + name + `0`. Strings are `0x08` + UTF-8 + `0`; numbers are 8-byte
//! little-endian doubles right before their key; the deck is `0x2d` for deck 1 and
//! `0x0f n` for deck n. Times count seconds from 2001-01-01 (Apple's reference date).
//!
//! The database is opened read-only.

use crate::{DeckStatus, LiveStatus, Source, Track};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Seconds between 1970-01-01 and 2001-01-01.
const APPLE_EPOCH: f64 = 978_307_200.0;
/// How many recent history items to read (enough for the last track of each deck).
const RECENT: u32 = 8;

#[derive(Debug, Clone, PartialEq)]
struct Played {
    deck: Option<u8>,
    artist: String,
    title: String,
    /// When it became audible, seconds since 2001-01-01.
    started: f64,
    duration: Option<f64>,
}

pub struct DjaySource {
    db: PathBuf,
    conn: Option<Connection>,
    confirm: Duration,
    /// Newest items, newest first.
    recent: Vec<(i64, Played)>,
    /// History row on air, and the newest one waiting for its confirmation delay.
    on_air: Option<(i64, Played)>,
    pending: Option<(i64, Instant)>,
    /// Newest row when djcast started: older tracks are only announced if still playing.
    baseline: Option<i64>,
    audible: bool,
    error: Option<String>,
}

impl DjaySource {
    pub fn new(confirm: Duration) -> Result<Self> {
        let db = library_path().context("djay library folder not found")?;
        Ok(Self {
            db,
            conn: None,
            confirm,
            recent: Vec::new(),
            on_air: None,
            pending: None,
            baseline: None,
            audible: true,
            error: None,
        })
    }

    fn read_recent(&mut self) -> Result<Vec<(i64, Played)>> {
        if self.conn.is_none() {
            if !self.db.exists() {
                bail!("djay library not found at {}", self.db.display());
            }
            let conn = Connection::open_with_flags(&self.db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
                .with_context(|| format!("opening {}", self.db.display()))?;
            conn.busy_timeout(Duration::from_millis(500))?;
            self.conn = Some(conn);
        }
        let rows = recent_items(self.conn.as_ref().unwrap());
        if rows.is_err() {
            self.conn = None; // reopen next time
        }
        rows
    }

    /// Follow the newest history item, once it has stayed the newest for the confirmation
    /// delay (a fader touched for a moment doesn't change the title) and something is heard.
    fn follow(&mut self, now: Instant) {
        let Some((row, played)) = self.recent.first().cloned() else { return };
        if self.on_air.as_ref().is_some_and(|(r, _)| *r == row) {
            self.pending = None;
            return;
        }
        let baseline = *self.baseline.get_or_insert(row);
        if row == baseline {
            // At start: the last track of an earlier set is not announced; one still playing is.
            if self.on_air.is_none() && still_playing(&played, apple_now()) {
                self.on_air = Some((row, played));
            }
            return;
        }
        if !self.audible {
            return;
        }
        match self.pending {
            Some((r, since)) if r == row => {
                if now.duration_since(since) >= self.confirm {
                    self.on_air = Some((row, played));
                    self.pending = None;
                }
            }
            _ => self.pending = Some((row, now)),
        }
    }
}

/// The newest history items, newest first.
fn recent_items(conn: &Connection) -> Result<Vec<(i64, Played)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT rowid, data FROM database2 WHERE collection = 'historySessionItems' ORDER BY rowid DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map([RECENT], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, data) = row?;
        if let Some(p) = decode(&data) {
            out.push((id, p));
        }
    }
    Ok(out)
}

fn decode(data: &[u8]) -> Option<Played> {
    let title = string(data, "title")?;
    Some(Played {
        deck: deck(data),
        artist: string(data, "artist").unwrap_or_default(),
        title,
        started: double(data, "startTime")?,
        duration: double(data, "duration"),
    })
}

/// Where `0x08` + `key` + `0` starts.
fn key_at(data: &[u8], key: &str) -> Option<usize> {
    let mut needle = vec![0x08];
    needle.extend_from_slice(key.as_bytes());
    needle.push(0);
    data.windows(needle.len()).position(|w| w == needle)
}

/// The string value right before `key`: `0x08` + UTF-8 + `0`.
fn string(data: &[u8], key: &str) -> Option<String> {
    let at = key_at(data, key)?;
    let end = at.checked_sub(1).filter(|&e| data[e] == 0)?;
    let start = data[..end].iter().rposition(|&b| b == 0x08)? + 1;
    Some(String::from_utf8_lossy(&data[start..end]).trim().to_string())
}

/// The double right before `key`.
fn double(data: &[u8], key: &str) -> Option<f64> {
    let at = key_at(data, key)?;
    let bytes: [u8; 8] = data.get(at.checked_sub(8)?..at)?.try_into().ok()?;
    let v = f64::from_le_bytes(bytes);
    v.is_finite().then_some(v)
}

fn deck(data: &[u8]) -> Option<u8> {
    let at = key_at(data, "deckNumber")?;
    match data.get(at.checked_sub(2)?..at)? {
        [_, 0x2d] => Some(1),
        [0x0f, n] if (1..=8).contains(n) => Some(*n),
        // An older item stored the deck as a double.
        _ => double(data, "deckNumber").filter(|d| (1.0..=8.0).contains(d)).map(|d| d as u8),
    }
}

fn apple_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()) - APPLE_EPOCH
}

/// Started less than its length (plus a minute) ago; without a length, in the last 10 minutes.
fn still_playing(p: &Played, now: f64) -> bool {
    now - p.started < p.duration.unwrap_or(540.0) + 60.0
}

/// `MediaLibrary.db` in the user's Music folder.
fn library_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    // Not yet checked against a Mac install.
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    Some(PathBuf::from(home?).join("Music").join("djay").join("djay Media Library").join("MediaLibrary.db"))
}

impl Source for DjaySource {
    fn name(&self) -> &'static str {
        "djay"
    }

    fn poll(&mut self) -> Result<Option<Track>> {
        match self.read_recent() {
            Ok(recent) => {
                self.recent = recent;
                self.error = None;
            }
            Err(e) => {
                self.error = Some(format!("{e:#}"));
                return Err(e);
            }
        }
        self.follow(Instant::now());
        Ok(self.on_air.as_ref().map(|(_, p)| Track {
            artist: p.artist.clone(),
            title: p.title.clone(),
            album: None,
            deck: p.deck,
        }))
    }

    fn set_audible(&mut self, audible: bool) {
        self.audible = audible;
    }

    fn live_status(&self) -> Option<LiveStatus> {
        // The last track heard on each deck.
        let mut decks: Vec<DeckStatus> = Vec::new();
        for (row, p) in &self.recent {
            let Some(deck) = p.deck else { continue };
            if decks.iter().any(|d| d.deck == deck) {
                continue;
            }
            let on_air = self.on_air.as_ref().is_some_and(|(r, _)| r == row);
            decks.push(DeckStatus {
                deck,
                title: p.title.clone(),
                artist: p.artist.clone(),
                elapsed: None,
                remaining: None,
                playing: false,
                visible: true,
                gain: 1.0,
                on_air,
            });
        }
        decks.sort_by_key(|d| d.deck);
        Some(LiveStatus {
            decks,
            on_air: self.on_air.as_ref().and_then(|(_, p)| p.deck),
            error: self.error.clone(),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// Two history items as djay Pro 6 wrote them, deck 1 then deck 2.
    const DECK1: &str = "54534146030003000300000000000000130000002b08414443486973746f727953657373696f6e4974656d000842354241314445312d324430332d303230322d363833412d304342433332463834334641000875756964000836324335394243422d343230392d304230422d354532422d374132313942463936463638000873657373696f6e55554944002b084144434d656469614974656d5469746c65494400086461393639353731386433376163393039343866393364393166616535323832000502084261636b20546f204c69666500087469746c6500084b6f6e76657820284652292c204c27416d6f726f73736f0008617274697374001400000000000000e0d2177640086475726174696f6e0008555338335a323436373135380008697372630000087469746c654944002d086465636b4e756d62657200300000cff7b36be760c84108737461727454696d650008616c676f72696464696d00086f726967696e536f7572636549440000";
    const DECK2: &str = "54534146030003000300000000000000130000002b08414443486973746f727953657373696f6e4974656d000845413934384444422d433244302d334230422d354544342d453541463735433934433233000875756964000836324335394243422d343230392d304230422d354532422d374132313942463936463638000873657373696f6e55554944002b084144434d656469614974656d5469746c65494400086433393862393563623634643963326338666564343338343865653132326162000502085468696e6b204f6620536f6d657468696e6700087469746c6500084b65727269204368616e646c6572000861727469737400140000000000000000000040b73d7b40086475726174696f6e00084445505834313430303037380008697372630000087469746c654944000f02086465636b4e756d62657200300093189414e760c84108737461727454696d650008616c676f72696464696d00086f726967696e536f7572636549440000";

    #[test]
    fn decodes_djay_history_items() {
        let a = decode(&hex(DECK1)).unwrap();
        assert_eq!((a.deck, a.artist.as_str(), a.title.as_str()), (Some(1), "Konvex (FR), L'Amorosso", "Back To Life"));
        assert_eq!(a.duration.map(|d| d.round()), Some(353.0)); // 5:53 in the library
        let b = decode(&hex(DECK2)).unwrap();
        assert_eq!((b.deck, b.artist.as_str(), b.title.as_str()), (Some(2), "Kerri Chandler", "Think Of Something"));
        // Both became audible on 2026-12-03, a few minutes apart.
        let day = |s: f64| ((s + APPLE_EPOCH) / 86_400.0).floor();
        assert_eq!(day(a.started), day(b.started));
        assert!(a.started > b.started && a.started - b.started < 600.0);
    }

    fn source() -> DjaySource {
        DjaySource {
            db: PathBuf::new(),
            conn: None,
            confirm: Duration::from_secs(4),
            recent: Vec::new(),
            on_air: None,
            pending: None,
            baseline: None,
            audible: true,
            error: None,
        }
    }

    fn played(title: &str, started: f64) -> Played {
        Played { deck: Some(1), artist: String::new(), title: title.into(), started, duration: Some(300.0) }
    }

    #[test]
    fn new_tracks_follow_after_the_delay_and_old_sets_are_not_announced() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let mut src = source();
        // Started with last night's track as the newest item: nothing on air.
        src.recent = vec![(10, played("Last night", apple_now() - 86_400.0))];
        src.follow(s(0));
        assert!(src.on_air.is_none());
        // A track becomes audible: on air after the confirmation delay.
        src.recent.insert(0, (11, played("Now", apple_now())));
        src.follow(s(1));
        assert!(src.on_air.is_none());
        src.follow(s(5));
        assert_eq!(src.on_air.as_ref().unwrap().1.title, "Now");
        // While nothing is heard, a newer item waits.
        src.audible = false;
        src.recent.insert(0, (12, played("Next", apple_now())));
        src.follow(s(10));
        src.follow(s(20));
        assert_eq!(src.on_air.as_ref().unwrap().1.title, "Now");
    }

    #[test]
    fn a_track_still_playing_at_start_is_announced() {
        let mut src = source();
        src.recent = vec![(10, played("Playing", apple_now() - 60.0))];
        src.follow(Instant::now());
        assert_eq!(src.on_air.as_ref().unwrap().1.title, "Playing");
    }
}
