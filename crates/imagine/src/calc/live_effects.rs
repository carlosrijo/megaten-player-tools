//! The status effects on the character read live ("Capture live"): incense, food, buff items, the buffs of skills, and
//! what each gives, the way the server counts them (comp_hack ActiveEntityState::GetAdditionalCorrectTbls and
//! TokuseiManager):
//!   * the status's own stat table (StatusData correctTbl, reference\status-effects.tsv): once, or once per stack when
//!     its stackType is 2 (Max HP Up EX x5 is +50% Max HP);
//!   * the status's tokusei (the server's SStatusData, [`GameData::status_tokusei`]): once per status.
//!
//! When an effect ends is kept as a Unix time, so a rebuild later counts only what is still on. The game keeps a
//! timed effect's end on its effects clock (`LiveStatus::expiry`, seconds); a day-long item keeps its real end (a Unix
//! time) as its "length". Those items' two numbers tie the effects clock to the wall clock (within about a minute: the
//! client sets the expiry from the time left when the server told it), so they are used to place the others' ends.
//! Without one, the latest start of a timed effect stands in for "now" on that clock (a timed effect can't have started
//! after it is seen), which can make an end look later than it is. A live capture does better: it keeps the frame clock
//! and works out the effects clock exactly once an effect goes on while it watches ([`LiveSave::from_read_clock`]).

use crate::data::memfs::MemPath;
use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{Value, json};

use super::effect::Effect;
use super::item_effects::ItemEffects;
use crate::Result;
use crate::data::game_data::{self, GameData};
use crate::data::json;
use crate::data::store::Store;
use crate::game::demon_reader::LiveStatus;

/// A "length" this big is a Unix time (the end of a day-long item), not milliseconds.
const UNIX_LENGTH: u32 = 1_000_000_000;

/// One status effect as saved: its id, stack count and when it ends (Unix seconds; None: no timer).
#[derive(Debug, Clone, PartialEq)]
pub struct SavedStatus {
    pub id: i32,
    pub stack: i32,
    pub ends: Option<i64>,
}

/// What "Capture live" saved (cache\live-effects.json).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LiveSave {
    /// when it was read (Unix seconds)
    pub read_at: i64,
    /// true when no day-long item tied the effects clock to the wall clock (the timed ends are then guesses on the late side)
    pub rough: bool,
    pub statuses: Vec<SavedStatus>,
}

impl LiveSave {
    /// From the game's list read at `now` (Unix seconds).
    pub fn from_read(list: &[LiveStatus], now: i64) -> LiveSave {
        Self::from_read_clock(list, now, None)
    }

    /// From the game's list read at `now` (Unix seconds), with the effects clock now when it is known exactly
    /// (`game_clock::BuffClock`, kept over a live capture's ticks). Without it the clock is placed from the
    /// day-long items, which were 21.5 s ahead on Rubito on 2026-12-10: a 30-s Pulse then read as gone after 8 s.
    pub fn from_read_clock(list: &[LiveStatus], now: i64, effects_clock: Option<f64>) -> LiveSave {
        // the effects clock now: day-long items say it (expiry - time left), else the latest start of a timed effect
        let mut anchors: Vec<f64> = list.iter().filter(|s| s.duration >= UNIX_LENGTH && s.expiry >= 0.0).map(|s| s.expiry as f64 - (s.duration as f64 - now as f64)).collect();
        anchors.sort_by(f64::total_cmp);
        let rough = anchors.is_empty() && effects_clock.is_none();
        let clock = if let Some(c) = effects_clock {
            c
        } else if anchors.is_empty() {
            list.iter().filter(|s| s.duration < UNIX_LENGTH && s.expiry >= 0.0).map(|s| s.expiry as f64 - s.duration as f64 / 1000.0).fold(f64::NAN, f64::max)
        } else {
            anchors[anchors.len() / 2]
        };
        let statuses = list
            .iter()
            .map(|s| {
                let ends = if s.duration >= UNIX_LENGTH {
                    Some(s.duration as i64)
                } else if s.expiry < 0.0 || !clock.is_finite() {
                    None
                } else {
                    Some(now + (s.expiry as f64 - clock).round().max(0.0) as i64)
                };
                SavedStatus { id: s.id, stack: s.stack.max(1), ends }
            })
            .collect();
        LiveSave { read_at: now, rough, statuses }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "note": "The status effects on the character at the last Capture live (BABEL): status id, stack count, when it ends (Unix seconds; null: no timer).",
            "read_at": self.read_at,
            "rough": self.rough,
            "statuses": self.statuses.iter().map(|s| json!({ "id": s.id, "stack": s.stack, "ends": s.ends })).collect::<Vec<_>>(),
        })
    }

    pub fn from_value(v: &Value) -> LiveSave {
        LiveSave {
            read_at: v.get("read_at").and_then(Value::as_i64).unwrap_or(0),
            rough: v.get("rough").and_then(Value::as_bool).unwrap_or(false),
            statuses: json::arr(v.get("statuses"))
                .map(|s| SavedStatus { id: json::int(s.get("id")), stack: json::int(s.get("stack")).max(1), ends: s.get("ends").and_then(Value::as_i64) })
                .collect(),
        }
    }

    pub fn save(&self, store: &Store) -> Result<()> {
        crate::data::memfs::create_dir_all(store.cache_dir())?;
        json::save(store.live_effects_path(), &self.to_value())
    }

    /// The saved list, or None when nothing was captured yet.
    pub fn load(store: &Store) -> Result<Option<LiveSave>> {
        let p = store.live_effects_path();
        if !p.mem_exists() {
            return Ok(None);
        }
        Ok(Some(LiveSave::from_value(&json::load(p)?)))
    }

    /// The effects still on at `now` (no timer, or ending later).
    pub fn active(&self, now: i64) -> impl Iterator<Item = &SavedStatus> {
        self.statuses.iter().filter(move |s| s.ends.is_none_or(|e| e > now))
    }
}

/// A status effect's name as the game gives it; for one the client has no name for, a plain description (never the id).
pub fn status_label(id: i32) -> String {
    game_data::status_name(id).map(str::to_string).unwrap_or_else(|| "An effect the game data has no name for".to_string())
}

/// One row of reference\status-effects.tsv: stackType, the picture's file name, [(CorrectTbl id, type, value)].
struct StatusRow {
    stack_type: i32,
    icon: String,
    correct: Vec<(String, i32, f64)>,
    desc: String,
}

/// A status's row of reference\status-effects.tsv.
fn status_row(id: i32) -> Option<&'static StatusRow> {
    static T: OnceLock<HashMap<i32, StatusRow>> = OnceLock::new();
    T.get_or_init(|| {
        let mut m = HashMap::new();
        for r in game_data::reference_tsv("status-effects.tsv").unwrap_or_default().rows() {
            let (Some(id), Some(st)) = (r.first().and_then(|s| crate::fmt::parse_i32(s)), r.get(1).and_then(|s| crate::fmt::parse_i32(s))) else { continue };
            let correct = r
                .get(4)
                .unwrap_or(&"")
                .split(';')
                .filter_map(|e| {
                    let p: Vec<&str> = e.split(',').collect();
                    (p.len() == 3).then(|| Some((p[0].to_string(), crate::fmt::parse_i32(p[1])?, crate::fmt::parse_f64(p[2])?))).flatten()
                })
                .collect();
            let desc = r.get(5).map(|s| s.replace("\\n", "\n").trim().to_string()).unwrap_or_default();
            m.insert(id, StatusRow { stack_type: st, icon: r.get(3).map(|s| s.trim().to_string()).unwrap_or_default(), correct, desc });
        }
        m
    })
    .get(&id)
}

/// The client's picture of a status (a file name in Interface\tga or tga2, no extension), or None.
pub fn status_icon(id: i32) -> Option<&'static str> {
    status_row(id).map(|r| r.icon.as_str()).filter(|s| !s.is_empty())
}

/// The game's description of a status (its tooltip text), or None.
pub fn status_text(id: i32) -> Option<&'static str> {
    status_row(id).map(|r| r.desc.as_str()).filter(|s| !s.is_empty())
}

/// The note on a number read from a status's description.
pub const FROM_TEXT_NOTE: &str = "from the game's description";

/// What one status effect gives (source "status", item = its name):
///   * its stat table (StatusData), once or once per stack;
///   * its tokusei from the server's status list, when the sealed data has NewMoon's ([`GameData::status_tokusei`]);
///   * else, for a status with neither, the numbers its own description states ("+15% LB Power, +15% TA Power"):
///     NewMoon's own incenses and buffs say what they do only there. A status with a stat table is never read from its
///     text as well (the text often repeats the table: counting both would count it twice).
pub fn effects_of(fx: &ItemEffects, data: &GameData, s: &SavedStatus) -> Result<Vec<Effect>> {
    let name = status_label(s.id);
    let mut out = Vec::new();
    let row = status_row(s.id);
    let times = if row.is_some_and(|r| r.stack_type == 2) { s.stack.max(1) as f64 } else { 1.0 };
    if let Some(row) = row {
        for (cid, typ, v) in &row.correct {
            // MOVE1 and MOVE2 (walking and running speed) are both "Movement Speed": a status that raises both by the
            // same amount is one "Movement Speed +50%", not +100% (the game names only MOVE2: stat-labels-game.tsv)
            if cid == "MOVE1" && row.correct.iter().any(|(c, t, w)| c == "MOVE2" && t == typ && w == v) {
                continue;
            }
            // types 1 and 2 are both percents on the server (two percent pools, ActiveEntityState::AdjustStats); the
            // effect calculator reads only 1 as one. Max HP Up EX is HP_MAX type 2 +10: "Max HP +10%" a stack.
            let typ = if *typ == 2 { 1 } else { *typ };
            out.push(fx.correct(cid, typ, v * times, "always", "status", &name));
        }
    }
    // NewMoon's own status list (sealed, when there is one) is the server's: its tokusei count beside the stat table
    let newmoon_list = !data.without_sealed() && crate::data::pack::entry(crate::data::pack::SSTATUS).is_some();
    if newmoon_list {
        for tid in data.status_tokusei(s.id) {
            out.extend(fx.tokusei(tid, "status", &name)?);
        }
    }
    if out.is_empty() {
        // NewMoon's own text: the numbers it states
        let desc = status_text(s.id).unwrap_or("");
        for (label, value, pct, cond) in text_numbers(desc) {
            // a "During the Daily Mission, ..." effect is named by when it holds ("during the Daily Mission")
            let note = match super::effect::rx::m(desc, r"^\s*(During [^,.:\n]+)").filter(|_| cond == "situational") {
                Some(m) => format!("d{}", &m[1][1..]),
                None => FROM_TEXT_NOTE.to_string(),
            };
            out.push(Effect { label, value: Some(value * times), pct, cond: cond.into(), cond_note: note, source: "status".into(), item: name.clone(), ..Default::default() });
        }
    }
    if out.is_empty() && !newmoon_list {
        // last, comp_hack's list (right for most statuses, not for the ones NewMoon changed: see
        // GameData::status_tokusei). Incense of the Heavens (640, "Both Limit Break Chance and Power are increased.")
        // gets its +20% / +20% from it, as NewMoon's item text says.
        for tid in data.status_tokusei(s.id) {
            out.extend(fx.tokusei(tid, "status", &name)?.into_iter().map(|mut e| {
                if e.cond_note.is_empty() {
                    e.cond_note = FROM_LIST_NOTE.to_string();
                }
                e
            }));
        }
    }
    Ok(out)
}

/// The note on a number from comp_hack's status list (the status's own data and text have none).
pub const FROM_LIST_NOTE: &str = "from the server data's status list";

/// The numbers a status's description states: (label, value, percent, "always" | "digitalized"). Reads phrases with a
/// signed number ("LB Power +15%", "+15% TA Power", "Critical Rate: +50", "Close-Range, Long-Range, Spell: +10") and
/// "Increases / Reduces <what> by N%"; "while Digitalized" makes it count only then. Phrases without a number ("Limit
/// Break Chance is increased."), multipliers ("1.5x") and enemy-only statuses give nothing.
pub fn text_numbers(desc: &str) -> Vec<(String, f64, bool, &'static str)> {
    use super::effect::rx;
    use super::tooltip_parser::TooltipParser;
    let mut out = Vec::new();
    // one line: the description wraps sentences across lines; a line that ends in a number and is followed by one that
    // starts with a capital is a sentence of its own ("... by 100%\nReduces ...")
    let mut text = String::new();
    for line in desc.replace('\r', "").split('\n') {
        let line = line.trim();
        if !text.is_empty() {
            let ends_in_number = text.trim_end().ends_with(|c: char| c.is_ascii_digit() || c == '%');
            text.push_str(if ends_in_number && line.starts_with(|c: char| c.is_ascii_uppercase()) { ". " } else { " " });
        }
        text.push_str(line);
    }
    let text = rx::rep(&text, r"\s+", " ");
    if rx::is(&text, r"^\s*Enemy only") {
        return out;
    }
    // "During the Daily Mission, the following effects are bestowed: ..." holds only then: shown, not counted
    let during = rx::is(&text, r"^\s*During\b");
    // sentences and bullets: "*", "・", ";" and a full stop (not a decimal point)
    for sentence in rx::split(&text, r"\s*(?:[*;・]|\.(?:\s|$))\s*") {
        let sentence = sentence.trim();
        let cond = if during {
            "situational"
        } else if rx::is(sentence, r"\bwhile digitali[sz]ed\b") {
            "digitalized"
        } else {
            "always"
        };
        let sentence = rx::rep(sentence, r"\s*\bwhile digitali[sz]ed\b", "");
        if let Some(m) = rx::m(&sentence, r"^(?:.*?,\s*)?(increases|raises|boosts|reduces|decreases|lowers)\s+(.+?)\s+by\s+(\d+(?:\.\d+)?)(%?)(?:\s|$)") {
            let neg = rx::is(&m[1], "^(reduces|decreases|lowers)$");
            if let Some(v) = crate::fmt::parse_f64(&m[3]) {
                out.push((label_of(&m[2]), if neg { -v } else { v }, !m[4].is_empty(), cond));
            }
            continue;
        }
        for part in TooltipParser::split_parts(&sentence) {
            let part = part.trim();
            let (label, sign, num, pct) = if let Some(m) = rx::m(part, r"^([+\-])\s*(\d[\d,]*(?:\.\d+)?)(%?)\s+(.+)$") {
                (m[4].to_string(), m[1].to_string(), m[2].to_string(), !m[3].is_empty())
            } else if let Some(m) = rx::m(part, r"^(.+?)\s*:?\s*([+\-])\s*(\d[\d,]*(?:\.\d+)?)(%?)$") {
                (m[1].to_string(), m[2].to_string(), m[3].to_string(), !m[4].is_empty())
            } else {
                continue;
            };
            let Some(v) = crate::fmt::parse_f64(&num.replace(',', "")) else { continue };
            let label = label_of(&label);
            if label.is_empty() || rx::is(&label, r"\d") {
                continue;
            }
            out.push((label, if sign == "-" { -v } else { v }, pct, cond));
        }
    }
    out
}

/// A label from a description as the bonus list names it: "your XP gain" -> "XP gain", "Critical Rate" -> "Critical"
/// (the game's stat name), the rest as written.
fn label_of(s: &str) -> String {
    use super::effect::rx;
    // "the following effects are bestowed: Experience Points Gained" -> what comes after the last colon
    let s = s.trim().trim_end_matches(':');
    let s = s.rsplit(": ").next().unwrap_or(s);
    let l = rx::rep(s.trim(), r"^(?:your|the|all of your)\s+", "");
    let l = if rx::is(&l, r"^Critical (Rate|Chance)$") { "Critical".to_string() } else { l };
    let mut c = l.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(id: i32, duration: u32, expiry: f32) -> LiveStatus {
        LiveStatus { id, duration, expiry, stack: 1, raw: Vec::new() }
    }

    #[test]
    fn ends_from_the_day_long_items() {
        let now = 1_796_800_000;
        // a 7-day card ending in 30,000 s, at expiry 130,000 on the effects clock: that clock reads 100,000 now
        let list = [st(1088, (now + 30_000) as u32, 130_000.0), st(635, 1_800_000, 100_600.0), st(2559, 0, -1.0)];
        let s = LiveSave::from_read(&list, now);
        assert!(!s.rough);
        assert_eq!(s.statuses[0].ends, Some(now + 30_000));
        assert_eq!(s.statuses[1].ends, Some(now + 600));
        assert_eq!(s.statuses[2].ends, None);
        assert_eq!(s.active(now + 601).count(), 2);
    }

    #[test]
    fn an_exact_effects_clock_wins_over_the_day_long_items() {
        let now = 1_796_800_000;
        // the card puts the clock at 100,000, but it really reads 99,978.5 (the card 21.5 s ahead, as on Rubito
        // 2026-12-10): a Pulse put on at 99,978 (30 s) ends in 29.5 s, not in 8 s
        let list = [st(1088, (now + 30_000) as u32, 130_000.0), st(411, 30_000, 100_008.0)];
        assert_eq!(LiveSave::from_read(&list, now).statuses[1].ends, Some(now + 8));
        let s = LiveSave::from_read_clock(&list, now, Some(99_978.5));
        assert!(!s.rough);
        assert_eq!(s.statuses[1].ends, Some(now + 30));
        assert_eq!(s.statuses[0].ends, Some(now + 30_000));
    }

    #[test]
    fn without_a_day_long_item_the_latest_start_is_now() {
        let now = 1_796_800_000;
        // started at 1,000 (30 min long, ends 2,800) and at 1,500 (1 h, ends 5,100): now is taken as 1,500
        let s = LiveSave::from_read(&[st(635, 1_800_000, 2_800.0), st(173, 3_600_000, 5_100.0)], now);
        assert!(s.rough);
        assert_eq!(s.statuses[0].ends, Some(now + 1_300));
        assert_eq!(s.statuses[1].ends, Some(now + 3_600));
    }

    #[test]
    fn saved_and_loaded_again() {
        let s = LiveSave { read_at: 5, rough: true, statuses: vec![SavedStatus { id: 173, stack: 5, ends: Some(9) }, SavedStatus { id: 2559, stack: 1, ends: None }] };
        assert_eq!(LiveSave::from_value(&s.to_value()), s);
    }

    #[test]
    fn numbers_from_the_description() {
        let n = |d: &str| text_numbers(d).into_iter().map(|(l, v, p, c)| format!("{l} {v}{} {c}", if p { "%" } else { "" })).collect::<Vec<_>>();
        assert_eq!(n("Knockback from receiving attacks is temporarily\nnullified. +15% LB Power, +15% TA Power"), ["LB Power 15% always", "TA Power 15% always"]);
        assert_eq!(n("For 15 minutes, TA Chance +5%,\nTA Power +5%, +30% all affinity damage, \nLB Power +15%"), ["TA Chance 5% always", "TA Power 5% always", "All affinity damage 30% always", "LB Power 15% always"]);
        assert_eq!(n("Increases Digitalize duration by 100%\nReduces overall damage dealt by 25% while \nDigitalized."), ["Digitalize duration 100% always", "Overall damage dealt -25% digitalized"]);
        assert_eq!(n("* Critical Rate: +50\n* Close-Range, Long-Range, Spell: +10\n* Null Knockback"), ["Critical 50 always", "Close-Range 10 always", "Long-Range 10 always", "Spell 10 always"]);
        assert_eq!(n("LB Chance +100%, LB Power +50%.\n    Status RES -150, Damage Dealt +15%,\n    Damage Taken -6%, LB Cap +1000.\n    Active during the Halloween invasion."),
            ["LB Chance 100% always", "LB Power 50% always", "Status RES -150 always", "Damage Dealt 15% always", "Damage Taken -6% always", "LB Cap 1000 always"]);
        assert_eq!(n("During the Daily Mission, the following effects\nare bestowed:\n\nExperience Points Gained: +20%\nDigitalize Points Gained: +20%"),
            ["Experience Points Gained 20% situational", "Digitalize Points Gained 20% situational"]);
        assert!(n("Limit Break Chance is increased for 5 minutes.").is_empty());
        assert!(n("Enemy only. Increases Technical Attack Chance and\nPower.").is_empty());
    }

    #[test]
    fn numbers_from_the_list_only_when_the_game_text_has_none() {
        let data = std::sync::Arc::new(GameData::new());
        let fx = ItemEffects::new(std::sync::Arc::clone(&data), "NEUTRAL", 99, indexmap::IndexMap::new());
        let lines = |id: i32| {
            effects_of(&fx, &data, &SavedStatus { id, stack: 1, ends: None }).unwrap().iter().map(|e| format!("{} {:?}{}", e.label, e.value, if e.pct { "%" } else { "" })).collect::<Vec<_>>()
        };
        // Incense of the Heavens: no stat table, text without numbers ("Both Limit Break Chance and Power are
        // increased."); comp_hack's list gives +20% / +20%, as NewMoon's item text says ("+20% to one ally's Limit Break
        // chance and power")
        let heavens = lines(640);
        assert_eq!(heavens.len(), 2, "{heavens:?}");
        assert!(heavens.iter().all(|l| l.contains("Some(20.0)")), "{heavens:?}");
        // Beef Bowl: NewMoon's text wins over comp_hack's list (which says +380% damage at low HP)
        let beef = lines(600);
        assert!(beef.iter().any(|l| l.starts_with("Digitalize duration Some(100.0)")), "{beef:?}");
        assert!(!beef.iter().any(|l| l.contains("380")), "{beef:?}");
    }

    #[test]
    fn a_stacked_status_counts_once_per_stack() {
        // Max HP Up EX (173): HP_MAX type 2 +10, stackType 2; five stacks are +50% Max HP
        let data = std::sync::Arc::new(GameData::new());
        let fx = ItemEffects::new(std::sync::Arc::clone(&data), "NEUTRAL", 99, indexmap::IndexMap::new());
        let e = effects_of(&fx, &data, &SavedStatus { id: 173, stack: 5, ends: None }).unwrap();
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!(e[0].value, Some(50.0));
        assert!(e[0].pct);
        assert_eq!(e[0].item, "Max HP Up EX");
    }
}
