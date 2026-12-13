//! Capture live: a live capture the player starts and stops (the page's purple button, or the live panel's Stop).
//!
//! Nothing is written to disk (the user's wish, 2026-12-08): the capture runs the same snapshot and rebuild steps as
//! Take snapshot, but on a thread whose data files go to memory (`imagine::data::memfs`): a snapshot's CSV row, the
//! caches, the effects and the page data all live in the capture's [`Overlay`], read through to the disk for anything
//! it hasn't written. The page's `load` reads through the same overlay while the capture runs; stopping throws it away,
//! and the page loads the character's files again, as they were.
//!
//! While it runs, a thread reads the active character every second (`Pipeline::live_tick`: the effects on it, its
//! HP/MP and level, whether it is digitalized, and a fingerprint of the worn gear; a few small reads) and every minute
//! its expertise and toggles again (`Expertise::read`). A gear change, once the gear has stayed the same for a tick,
//! reads everything a snapshot reads again (gear, the 12 stats...). When anything changed, the page data is rebuilt (in
//! memory) and the page is told (`{"live":{"changed":true}}`, it loads again). The live panel (live.html, a small
//! window above the game) is sent after every tick: HP/MP, the effects with their ends, and the Overview's "Key stats
//! and affinities" in both modes, which the main page works out with the Overview's own code and hands over after
//! every load (`livePanelSheet`), so the panel's numbers are the Overview's.
//!
//! A child module of `main_form` so it can use the form's own state.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use imagine::data::memfs::{self, Overlay};
use imagine::user_error;
use serde_json::{Value, json};

use super::MainForm;
use crate::backend::EntryExt;
use crate::ui::PanelKind;

/// How often the game is read while the capture runs.
const TICK: Duration = Duration::from_secs(1);

/// A running live capture.
pub(super) struct Run {
    stop: Arc<AtomicBool>,
    pub(super) name: String,
    pub(super) started: chrono::DateTime<chrono::Local>,
    /// where its data files are kept (in memory)
    overlay: Arc<Overlay>,
}

/// The live capture's state on the form.
#[derive(Default)]
pub(super) struct Live {
    run: Mutex<Option<Run>>,
    /// the last reading for the panel: name, at, vitals or error, effects, rough
    reading: Mutex<Option<Value>>,
    /// the Overview's key stats and affinities, from the main page (`livePanelSheet`)
    sheet: Mutex<Option<Value>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// When the real CSV on disk was last written (a Take snapshot during the capture moves it).
fn disk_time(csv: &str) -> Option<SystemTime> {
    std::fs::metadata(csv).and_then(|m| m.modified()).ok()
}

impl MainForm {
    /// Whether a live capture runs, and for whom: the page's `liveState` (and `liveStart` / `liveStop`'s answer).
    pub(super) fn live_state(&self) -> Value {
        match lock(&self.live.run).as_ref() {
            Some(r) => json!({ "running": true, "name": r.name, "since": r.started.format("%Y-%m-%dT%H:%M:%S").to_string() }),
            None => json!({ "running": false }),
        }
    }

    /// The live capture's files in memory, while it runs for this character (the page's `load` reads through them).
    pub(super) fn live_overlay(&self, name: &str) -> Option<Arc<Overlay>> {
        lock(&self.live.run).as_ref().filter(|r| r.name.eq_ignore_ascii_case(name)).map(|r| r.overlay.clone())
    }

    /// Start a live capture of the active character: everything a snapshot reads, the demons and the effects, once (so
    /// the page is current at once), all kept in memory; open the live panel at its game window, then keep reading.
    pub(super) fn live_start(self: &Arc<Self>) -> Result<String> {
        let e = self.require_active("No character is selected yet. Log in to the game, then pick the character.")?;
        if self.no_writes() {
            return Err(user_error("Not reading the game during a capture run."));
        }
        if lock(&self.live.run).is_some() {
            return Ok(self.live_state().to_string());
        }
        let name = e.name().to_string();
        let dir = self.char_dir(&e);
        let csv = e.csv.clone().unwrap_or_default();
        let game = self.backend.find_client(&name)?;
        let overlay = Overlay::new();
        self.guarded(|| {
            let _mem = memfs::enter(overlay.clone());
            let _shared = imagine::memory::share_sweeps();
            self.live_read_all(&name, &dir, &csv)
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        *lock(&self.live.run) = Some(Run { stop: stop.clone(), name: name.clone(), started: chrono::Local::now(), overlay: overlay.clone() });
        *lock(&self.live.reading) = None;
        *lock(&self.live.sheet) = None;
        imagine::log_info!("capture live: started");
        let near = Some(game.main_window_handle()).filter(|h| *h != 0);
        self.ui.panel(PanelKind::Live, true, near);
        let me = self.clone();
        let icons = self.folder_url(&e, &std::path::Path::new("dash").join("skill-icons"));
        std::thread::spawn(move || {
            let _mem = memfs::enter(overlay);
            me.live_loop(name, dir, csv, icons, stop);
        });
        Ok(self.live_state().to_string())
    }

    /// Everything a snapshot reads (into a fresh copy of the CSV: the real one's rows, then this moment's), the effects
    /// and the demons, then the page data: on a thread inside the capture's overlay, so all of it stays in memory.
    fn live_read_all(&self, name: &str, dir: &std::path::Path, csv: &str) -> Result<String> {
        if !csv.is_empty() {
            if let Some(r) = lock(&self.live.run).as_ref() {
                r.overlay.forget(std::path::Path::new(csv));
            }
        }
        self.backend.take_snapshot(name, dir, csv)?;
        self.backend.capture_live_effects(name, dir)?;
        let _ = self.backend.comp_demons(name, dir, true); // the COMP list isn't always in memory: never fails the start
        self.backend.rebuild(dir, csv)?;
        Ok(String::new())
    }

    /// Stop the live capture (the page's button, the panel's Stop or ×, the app closing). What it kept in memory goes;
    /// the page loads the character's files again (the last snapshot: a Take snapshot keeps what is worn now).
    pub fn live_stop(&self) {
        self.live_stop_with(false);
    }

    /// [`Self::live_stop`]; `save`: the player asked (on the live panel) to keep this moment as a snapshot, which the
    /// page then takes (Take snapshot: it reads the game once more and adds the row).
    pub fn live_stop_with(&self, save: bool) {
        let run = lock(&self.live.run).take();
        self.ui.panel(PanelKind::Live, false, None);
        if let Some(r) = run {
            r.stop.store(true, Ordering::Relaxed);
            imagine::log_info!("capture live: stopped ({} files were kept in memory)", r.overlay.len());
            self.ui.post(json!({ "live": { "running": false, "changed": true, "save": save } }).to_string());
        }
    }

    /// The main page's "Key stats and affinities" for the panel (`livePanelSheet`): kept, and sent on at once.
    pub(super) fn live_set_sheet(&self, sheet: Value) {
        if lock(&self.live.run).is_none() {
            return;
        }
        *lock(&self.live.sheet) = Some(sheet);
        self.live_send_panel();
    }

    /// Send the live panel what it shows now (after each reading, a new sheet, and when its page asks: "ready").
    pub fn live_send_panel(&self) {
        let mut msg = lock(&self.live.reading).clone().unwrap_or_else(|| json!({ "starting": true }));
        msg["sheet"] = lock(&self.live.sheet).clone().unwrap_or(Value::Null);
        self.ui.panel_post(PanelKind::Live, json!({ "live": msg }).to_string());
    }

    /// The capture's own thread (inside its overlay: every data file it touches stays in memory). Each tick reads the
    /// character's parts with direct reads (`Pipeline::live_tick`) and compares them with the tick before, then redoes
    /// only what the change needs:
    ///   effects            nothing more to read (the tick saved them)
    ///   gear or stats      the quick snapshot (`Pipeline::live_snapshot`: gear, its records, the 12 stats; the saved
    ///                      digitalize demon), about a third of a whole one
    ///   alignment          the new alignment (`Pipeline::set_alignment`: the saved rows' gear lines again)
    ///   expertise/toggles  checked every 10 s (`Expertise::read`, a search over memory)
    ///   digitalize         the whole read (the demon is looked for again)
    /// then the page data once, without the parts none of these touch (`RebuildParts::CHARACTER`).
    fn live_loop(self: Arc<Self>, name: String, dir: PathBuf, csv: String, icons: Option<String>, stop: Arc<AtomicBool>) {
        let mut session = None;
        let mut effects = self.live_effects(&dir, icons.as_deref());
        let mut last_expertise = Instant::now();
        let ranks_path = imagine::data::store::Store::new(&dir).expertise_ranks_path();
        // what the last expertise read gave (its time stamp, "source", left out). Compared read with read: the page data
        // step writes the rank skills back into the same file, so the file after it never equals a fresh read.
        let read_ranks = || imagine::data::json::load(&ranks_path).ok().map(|mut v| {
            if let Some(o) = v.as_object_mut() {
                o.remove("source");
            }
            v
        });
        let mut ranks: Option<Value> = None;
        // the real CSV as it was: a Take snapshot during the capture writes it, and the capture then starts over from it
        let mut real_csv_at = disk_time(&csv);
        // what the last tick read of each part (None until the first tick)
        let mut gear: Option<Vec<(i32, u64)>> = None;
        let mut stats: Option<Vec<i32>> = None;
        let mut lnc: Option<i32> = None;
        let mut digi: Option<u32> = None;
        while !stop.load(Ordering::Relaxed) {
            let started = Instant::now();
            let mut what: Vec<&str> = Vec::new();
            if !csv.is_empty() && disk_time(&csv) != real_csv_at {
                // a Take snapshot: what is kept in memory is older than the files now; start over from them
                real_csv_at = disk_time(&csv);
                if let Some(r) = lock(&self.live.run).as_ref() {
                    r.overlay.clear();
                }
                session = None;
                what.push("snapshot");
            }
            let tick = self.backend.live_tick(&name, &dir, &mut session);
            if let Ok(t) = &tick {
                if t.changed && gear.is_some() {
                    what.push("effects");
                }
                // a part counts as changed against the tick before (the first tick only takes them in)
                let mut differs = |before: bool, part: &'static str| {
                    if before {
                        what.push(part);
                    }
                };
                if let Some(g) = &t.gear {
                    differs(gear.as_ref().is_some_and(|b| b != g), "gear");
                    gear = Some(g.clone());
                }
                differs(stats.as_ref().is_some_and(|b| *b != t.vitals.stats), "stats");
                stats = Some(t.vitals.stats.clone());
                // the side (Law / Neutral / Chaos), not the points: those move with nearly every kill
                let side = imagine::game::client_reader::lnc_name;
                differs(lnc.is_some_and(|b| side(b) != side(t.vitals.lnc)), "alignment");
                lnc = Some(t.vitals.lnc);
                differs(digi.is_some_and(|b| b != t.vitals.digi_demon), "digitalize");
                digi = Some(t.vitals.digi_demon);
            }
            // every 10 s the expertise and toggles (a switch skill turned on or off changes the totals)
            if last_expertise.elapsed() >= Duration::from_secs(10) && tick.is_ok() && !what.contains(&"snapshot") {
                last_expertise = Instant::now();
                if self.backend.read_expertise(&name, &dir).is_ok() {
                    let now = read_ranks();
                    if ranks.is_some() && now != ranks {
                        what.push("expertise");
                    }
                    ranks = now;
                }
            }
            if !what.is_empty() && !stop.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                let done = {
                    let _calc = self.calc.lock().unwrap_or_else(|p| p.into_inner());
                    let _shared = imagine::memory::share_sweeps();
                    self.live_update(&name, &dir, &csv, &what, lnc, &mut session)
                };
                match done {
                    Ok(()) => {
                        imagine::log_info!("capture live: {} changed, updated in {} ms", what.join(", "), t0.elapsed().as_millis());
                        effects = self.live_effects(&dir, icons.as_deref());
                        // the page loads again, and sends the panel its new key stats (livePanelSheet)
                        self.ui.post(json!({ "live": { "running": true, "changed": true } }).to_string());
                    }
                    Err(e) => imagine::log_warn!(
                        "capture live: {} changed, not updated ({})",
                        what.join(", "),
                        if imagine::error::is_user_error(&e) { "user error" } else { "error" }
                    ),
                }
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let reading = match &tick {
                Ok(t) => json!({
                    "name": name, "running": true, "at": chrono::Utc::now().timestamp(),
                    "vitals": { "level": t.vitals.level, "hp": t.vitals.hp, "maxHp": t.vitals.max_hp, "mp": t.vitals.mp, "maxMp": t.vitals.max_mp, "digitalized": t.vitals.digitalized },
                    "effects": effects.0, "rough": effects.1,
                }),
                Err(e) => json!({ "name": name, "running": true, "error": e.to_string(), "effects": effects.0, "rough": effects.1 }),
            };
            *lock(&self.live.reading) = Some(reading);
            self.live_send_panel();
            // the next tick a second after this one started
            while started.elapsed() < TICK && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    /// What a tick's changes (`what`) need, then the page data once (see [`Self::live_loop`]). On the capture's thread.
    fn live_update(&self, name: &str, dir: &std::path::Path, csv: &str, what: &[&str], lnc: Option<i32>, session: &mut Option<imagine::build::pipeline::LiveSession>) -> Result<()> {
        let has = |p: &str| what.contains(&p);
        if has("snapshot") {
            // after a Take snapshot: everything again, from the files it wrote
            self.live_read_all(name, dir, csv)?;
            return Ok(());
        }
        if has("alignment") {
            if let Some(v) = lnc {
                self.backend.set_alignment(dir, csv, Some(imagine::game::client_reader::lnc_name(v)))?;
            }
        }
        if has("gear") || has("stats") || has("alignment") || has("digitalize") {
            // the CSV's rows again, then this moment's; a digitalize change looks for the demon again
            if !csv.is_empty() {
                if let Some(r) = lock(&self.live.run).as_ref() {
                    r.overlay.forget(std::path::Path::new(csv));
                }
            }
            self.backend.live_snapshot(name, dir, csv, !has("digitalize"), session)?;
        }
        if has("digitalize") {
            // the Digitalize page's unlocks and the summoned demon too (digitalizing with the demon that is out puts it away)
            return self.backend.rebuild(dir, csv).map(|_| ());
        }
        self.backend.rebuild_character(dir, csv)
    }

    /// The effects for the panel (dash\live.json, kept in memory, each with its picture's address) and whether their
    /// ends are rough.
    fn live_effects(&self, dir: &std::path::Path, icons: Option<&str>) -> (Value, bool) {
        let store = imagine::data::store::Store::new(dir);
        let live = imagine::data::json::load(store.dash_dir().join("live.json")).unwrap_or(Value::Null);
        let effects: Vec<Value> = live
            .get("effects")
            .and_then(Value::as_array)
            .map(|es| {
                es.iter()
                    .map(|e| {
                        let mut e = e.clone();
                        // the panel's page loads pictures from the data host, as the main page does (meta.skillIcons)
                        if let (Some(icon), Some(base)) = (e.get("icon").and_then(Value::as_str), icons) {
                            e["iconUrl"] = json!(format!("{base}{icon}.png"));
                        }
                        e
                    })
                    .collect()
            })
            .unwrap_or_default();
        (Value::Array(effects), live.get("rough").and_then(Value::as_bool).unwrap_or(false))
    }
}
