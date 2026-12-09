//! Port of `src/Build/DigitalizeDemon.cs`.
//!
//! The demon a character digitalizes with, as saved with each snapshot (cache\digitalize.json and the CSV's
//! "Digitalize demon record" column): the demon's own data, the learned assists and whether Mitama sets are boosted.
//! Enough to recompute what digitalizing gives without the game.
//!
//! The C# saved these records with `JsonSerializer` (default options + `IncludeFields`): PascalCase member names in
//! declaration order, the get-only `Summoned` and `Loaded` of `DemonRecord` last, a `byte[]` as base64, compact text,
//! non-ASCII and `<>&'+` escaped as `\uXXXX`. The helpers here write and read exactly that (the C# and the Rust program
//! read each other's files).

use crate::data::memfs::MemPath;
use std::path::Path;

use chrono::NaiveDateTime;
use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::Result;
use crate::calc::digitalize::{Digitalize, DigitalizeResult, correct_id};
use crate::calc::item_effects::NEEDS_STATS_NOTE;
use crate::context::Context;
use crate::data::game_data::GameData;
use crate::data::json::{self, At, Escape};
use crate::data::store::Store;
use crate::data::tga;
use crate::diag::log;
use crate::game::DemonRecord;
use crate::game::demon_reader::{self, Progress};
use crate::memory::GameMemory;

use super::demon_model::base64;
use super::item_icons;
use super::pipeline;

/// `DateTime.ToString("s")`.
pub fn iso_s(t: NaiveDateTime) -> String {
    t.format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// The demon a character digitalizes with (C# `record DigitalizeSave(TakenAt, DigitalizedWhenTaken, Demon, Assists, MitamaBoost)`).
/// `demon` is None only for a record read from a file that has none (the C# let `Demon` be null there).
#[derive(Debug, Clone, PartialEq)]
pub struct DigitalizeSave {
    pub taken_at: Option<String>,
    pub digitalized_when_taken: bool,
    pub demon: Option<DemonRecord>,
    pub assists: Option<Vec<i32>>,
    pub mitama_boost: bool,
}

// ---------- the JSON of a DemonRecord ----------

/// The record as `JsonSerializer.Serialize` wrote it (members in declaration order, then `Summoned` and `Loaded`).
pub fn demon_to_value(d: &DemonRecord) -> Value {
    json!({
        "Address": d.address,
        "Flags": d.flags,
        "Name": d.name,
        "Type": d.r#type,
        "Level": d.level,
        "ObjectId": d.object_id,
        "Hp": d.hp,
        "MaxHp": d.max_hp,
        "Mp": d.mp,
        "MaxMp": d.max_mp,
        "LiveValue": json!(d.live_value),
        "LiveBonus": json!(d.live_bonus),
        "GrowthType": d.growth_type,
        "Reunion": json!(d.reunion),
        "MitamaType": d.mitama_type,
        "MitamaRank": d.mitama_rank,
        "MitamaReunion": base64(&d.mitama_reunion),
        "MitamaSetsShown": d.mitama_sets_shown,
        "Skills": json!(d.skills),
        "Acquired": json!(d.acquired),
        "SoulPoints": d.soul_points,
        "ForceValues": d.force_values,
        "ForceStack": d.force_stack,
        "Equipment": d.equipment,
        "Familiarity": d.familiarity,
        "Summoned": d.summoned(),
        "Loaded": d.loaded(),
    })
}

fn int_list(v: Option<&Value>) -> Vec<i32> {
    json::arr(v).map(|x| json::int(Some(x))).collect()
}

fn opt_int_list(v: Option<&Value>) -> Option<Vec<i32>> {
    v.filter(|x| x.is_array()).map(|x| int_list(Some(x)))
}

/// `Convert.FromBase64String`: None when the text is not valid base64.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let b = s.as_bytes();
    if b.len() % 4 != 0 {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a') as u32 + 26),
            b'0'..=b'9' => Some((c - b'0') as u32 + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    for chunk in b.chunks(4) {
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n <<= 6;
            if i < 4 - pad {
                n |= val(c)?;
            }
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// A record read back from its JSON (`Summoned` and `Loaded` are computed, so they are ignored). None unless the node is an object.
pub fn demon_from_value(v: &Value) -> Option<DemonRecord> {
    if !v.is_object() {
        return None;
    }
    Some(DemonRecord {
        address: json::num(v.at("Address")).map(|d| d as i64).unwrap_or(0),
        flags: json::int(v.at("Flags")),
        name: json::str(v.at("Name")).unwrap_or_default(),
        r#type: json::int(v.at("Type")),
        level: json::int(v.at("Level")),
        object_id: json::num(v.at("ObjectId")).map(|d| d as u32).unwrap_or(0),
        hp: json::int(v.at("Hp")),
        max_hp: json::int(v.at("MaxHp")),
        mp: json::int(v.at("Mp")),
        max_mp: json::int(v.at("MaxMp")),
        live_value: int_list(v.at("LiveValue")),
        live_bonus: int_list(v.at("LiveBonus")),
        growth_type: json::int(v.at("GrowthType")),
        reunion: int_list(v.at("Reunion")),
        mitama_type: json::int(v.at("MitamaType")),
        mitama_rank: json::int(v.at("MitamaRank")),
        mitama_reunion: match v.at("MitamaReunion") {
            Some(Value::String(s)) => base64_decode(s)?,
            _ => Vec::new(),
        },
        mitama_sets_shown: json::arr(v.at("MitamaSetsShown")).map(|x| x.as_bool().unwrap_or(false)).collect(),
        skills: int_list(v.at("Skills")),
        acquired: int_list(v.at("Acquired")),
        soul_points: json::int(v.at("SoulPoints")),
        force_values: opt_int_list(v.at("ForceValues")),
        force_stack: opt_int_list(v.at("ForceStack")),
        equipment: opt_int_list(v.at("Equipment")),
        familiarity: json::num(v.at("Familiarity")).map(|f| f as i32),
        planned: None,
    })
}

/// A demon as a Demon Planner build ends (the page works it out from the saved build: app.js `rbpRecord`): { name,
/// type, level, growthType, reunion[12], mitamaType, mitamaRank, mitamaSlots[96], planned[96], skills[8],
/// equipment[4], forceStack[8] }. Enough for `Digitalize::compute`; nothing of it comes from the game. None unless it
/// is an object with a demon type.
pub fn planned_demon(v: &Value) -> Option<DemonRecord> {
    if !v.is_object() {
        return None;
    }
    let ty = json::int(v.at("type"));
    if ty <= 0 {
        return None;
    }
    let ints = |k: &str, len: usize, lo: i32, hi: i32| -> Vec<i32> {
        let mut out: Vec<i32> = int_list(v.at(k)).into_iter().take(len).map(|x| x.clamp(lo, hi)).collect();
        out.resize(len, 0);
        out
    };
    let skills = ints("skills", 8, 0, i32::MAX);
    let mut planned: Vec<bool> = json::arr(v.at("planned")).take(96).map(|x| x.as_bool().unwrap_or(false)).collect();
    planned.resize(96, false);
    Some(DemonRecord {
        name: json::str(v.at("name")).unwrap_or_default().chars().take(60).collect(),
        r#type: ty,
        level: json::int(v.at("level")).clamp(1, 99),
        growth_type: json::int(v.at("growthType")).max(0),
        reunion: ints("reunion", 12, 0, 9),
        mitama_type: json::int(v.at("mitamaType")).clamp(0, 4),
        mitama_rank: json::int(v.at("mitamaRank")).clamp(0, 12),
        mitama_reunion: ints("mitamaSlots", 96, 0, 127).into_iter().map(|x| x as u8).collect(),
        acquired: skills.iter().copied().filter(|&x| x > 0).collect(),
        skills,
        equipment: Some(ints("equipment", 4, 0, i32::MAX)),
        force_stack: Some(ints("forceStack", 8, 0, i32::MAX)),
        planned: Some(planned),
        ..Default::default()
    })
}

/// `JsonSerializer.Serialize(value, opts)` with the default options: compact, default encoder.
pub fn compact(v: &Value) -> String {
    json::serialize(v, Escape::Default, false)
}

impl DigitalizeSave {
    pub fn new(taken_at: Option<String>, digitalized_when_taken: bool, demon: DemonRecord, assists: Option<Vec<i32>>, mitama_boost: bool) -> DigitalizeSave {
        DigitalizeSave { taken_at, digitalized_when_taken, demon: Some(demon), assists, mitama_boost }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "TakenAt": self.taken_at,
            "DigitalizedWhenTaken": self.digitalized_when_taken,
            "Demon": self.demon.as_ref().map(demon_to_value),
            "Assists": self.assists,
            "MitamaBoost": self.mitama_boost,
        })
    }

    pub fn pack(&self) -> String {
        compact(&self.to_value())
    }

    /// None for an empty or unreadable text (the C# caught `JsonException`).
    pub fn unpack(text: &str) -> Option<DigitalizeSave> {
        if text.chars().all(char::is_whitespace) {
            return None;
        }
        let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        if !v.is_object() {
            return None;
        }
        Some(DigitalizeSave {
            taken_at: json::str(v.at("TakenAt")),
            digitalized_when_taken: json::truthy(v.at("DigitalizedWhenTaken")),
            demon: v.at("Demon").and_then(demon_from_value),
            assists: opt_int_list(v.at("Assists")),
            mitama_boost: json::truthy(v.at("MitamaBoost")),
        })
    }

    pub fn load(store: &Store) -> Result<Option<DigitalizeSave>> {
        let path = store.digitalize_path();
        if !path.mem_exists() {
            return Ok(None);
        }
        Ok(DigitalizeSave::unpack(&json::read_all_text(&path)?))
    }

    pub fn save(&self, store: &Store) -> Result<()> {
        crate::data::memfs::create_dir_all(store.cache_dir())?;
        crate::data::json::write_atomic(store.digitalize_path(), self.pack())?;
        Ok(())
    }

    /// Which demon counts: the one the character is digitalized with right now; otherwise the saved one, refreshed from
    /// the COMP when it's still there (matched by object id, or by type and name after a restart: object ids change per
    /// session). Assists and the Mitama boost are read again each time. None when there's no demon to go by.
    pub fn read(mem: &GameMemory, store: &Store, data: &GameData, now: NaiveDateTime) -> Result<Option<DigitalizeSave>> {
        let saved = DigitalizeSave::load(store)?;
        let progress = log::timed("snapshot: progress", || demon_reader::read_progress(mem), |p| match p { Some(p) => format!("found, {} entries in the learned-skill list", p.skills.as_ref().map_or(0, |s| s.len())), None => "not found".into() });
        // every record (the COMP's slot list is matched against them), and the ones with details
        let all = log::timed("snapshot: demons", || demon_reader::read_demons(mem, true), |d| format!("{} demon records", d.len()));
        let demons: Vec<&DemonRecord> = all.iter().filter(|d| d.loaded()).collect();
        let mut demon: Option<DemonRecord> = None;
        if let Some(p) = progress.as_ref().filter(|p| p.digitalized()) {
            demon = demons.iter().find(|d| d.object_id == p.digitalized_demon).map(|d| (*d).clone());
        }
        if demon.is_none() {
            if let Some(old) = saved.as_ref().and_then(|s| s.demon.as_ref()) {
                // the same object, else one with the same details; else, after a restart, the only one of its type and name
                // (stale copies of one demon count once). Two of a kind (Rubito's two Specter Lv 90s): the saved one as it was.
                let same: Vec<&&DemonRecord> = demons.iter().filter(|d| d.r#type == old.r#type && d.name == old.name).collect();
                let mut distinct: Vec<&DemonRecord> = Vec::new();
                for d in &same {
                    if !distinct.iter().any(|x| x.skills == d.skills && x.acquired == d.acquired && x.growth_type == d.growth_type) {
                        distinct.push(d);
                    }
                }
                demon = same
                    .iter()
                    .find(|d| d.object_id == old.object_id)
                    .or_else(|| same.iter().find(|d| pipeline::same_demon(d, old)))
                    .map(|d| (**d).clone())
                    .or_else(|| Some(if distinct.len() == 1 { distinct[0].clone() } else { old.clone() }));
            }
        }
        // the demons seen, and which one is summoned now (the Overview shows it): the COMP's slots when the game lists them
        pipeline::note_demons(store, &all, demon_reader::read_comp(mem, &all).as_deref(), now)?;
        let Some(demon) = demon else { return Ok(None) };
        let active = progress.as_ref().is_some_and(|p| p.digitalized() && demon.object_id == p.digitalized_demon);
        let assists = match &progress {
            Some(p) => Some(p.assists.clone()),
            None => saved.as_ref().and_then(|s| s.assists.clone()),
        };
        let boost = match progress.as_ref().filter(|p| p.skills.is_some()) {
            Some(p) => p.has_skill(data.mitama_set_boost_skill()?),
            None => saved.as_ref().is_some_and(|s| s.mitama_boost),
        };
        DigitalizeSave::save_progress(store, data, progress.as_ref(), now)?;
        Ok(Some(DigitalizeSave { taken_at: Some(iso_s(now)), digitalized_when_taken: active, demon: Some(demon), assists, mitama_boost: boost }))
    }

    /// The learned assists and the Mitama set boost as last read from the game (cache\digitalize-progress.json). They
    /// belong to the character, not to a demon, so switching the digitalize demon can use them without reading the game.
    /// Written by every read that has them: a snapshot, and the picker's "Load demons from the game".
    pub fn save_progress(store: &Store, data: &GameData, progress: Option<&Progress>, now: NaiveDateTime) -> Result<()> {
        let Some(progress) = progress else { return Ok(()) }; // not readable now: keep what was read before
        let boost = if progress.skills.is_some() {
            progress.has_skill(data.mitama_set_boost_skill()?)
        } else if let Some(p) = DigitalizeSave::load_progress(store) {
            p.mitama_boost
        } else {
            DigitalizeSave::load(store)?.is_some_and(|s| s.mitama_boost)
        };
        let run = || -> std::io::Result<()> {
            crate::data::memfs::create_dir_all(store.cache_dir())?;
            let v = json!({ "At": iso_s(now), "Assists": progress.assists, "MitamaBoost": boost });
            crate::data::memfs::write(store.digitalize_progress_path(), compact(&v))
        };
        let _ = run(); // catch (IOException or UnauthorizedAccessException) { }
        Ok(())
    }

    pub fn load_progress(store: &Store) -> Option<SeenProgress> {
        let path = store.digitalize_progress_path();
        if !path.mem_exists() {
            return None;
        }
        let text = json::read_all_text(&path).ok()?; // catch (JsonException or IOException) { return null; }
        let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        if !v.is_object() {
            return None;
        }
        Some(SeenProgress { assists: opt_int_list(v.at("Assists")), mitama_boost: json::truthy(v.at("MitamaBoost")) })
    }

    /// `Compute(ctx, level)`: what digitalizing with this demon gives.
    pub fn compute(&self, ctx: &Context, level: i32) -> Result<DigitalizeResult> {
        self.compute_with(&ctx.digitalize(level)?, ctx, level)
    }

    /// [`Self::compute`] with the calculator made by the caller (the same for every demon of a list).
    pub fn compute_with(&self, calc: &Digitalize, ctx: &Context, level: i32) -> Result<DigitalizeResult> {
        let demon = self.demon.as_ref().ok_or_else(|| anyhow::anyhow!("Value cannot be null. (Parameter 'd')"))?;
        let res = calc.compute(demon, self.assists.as_deref(), self.mitama_boost)?;
        // An effect that scales with a stat ("Strength +100 ÷ Luck"): worked out again with the character's stats while
        // digitalized: the last reading's own stats (saved when not digitalized) plus what the demon adds.
        if !res.effects.iter().any(|e| e.cond_note.contains(NEEDS_STATS_NOTE)) {
            return Ok(res);
        }
        let Some(own) = own_stats(&ctx.store) else { return Ok(res) };
        let mut stats = IndexMap::new();
        for (i, v) in own.iter().enumerate() {
            let add = res.stats.get(&(i as i32)).copied().unwrap_or(0);
            stats.insert(correct_id(i), (*v + add) as f64);
        }
        ctx.digitalize_with_stats(level, stats)?.compute(demon, self.assists.as_deref(), self.mitama_boost)
    }

    /// The demon's icon for the page (dash\demon.png): the client's own 32x32 icon (Interface\tga\<icon>.tga, the icon
    /// name and folder from GameData.DevilIconFile), converted to PNG. Kept as it was when the client or icon can't be read.
    pub fn save_icon(store: &Store, data: &GameData, pid: u32, r#type: i32) -> Result<()> {
        let Some(png) = DigitalizeSave::icon(store, data, pid, r#type)? else { return Ok(()) };
        let run = || -> std::io::Result<()> {
            crate::data::memfs::create_dir_all(store.dash_dir())?;
            crate::data::memfs::write(store.demon_picture_path(), &png)
        };
        let _ = run();
        Ok(())
    }

    /// A demon type's 32x32 icon as PNG: converted from the client's Interface\tga when the client is known (pid > 0) and
    /// kept in cache\demon-icons, else that kept copy. None when neither exists.
    pub fn icon(store: &Store, data: &GameData, pid: u32, r#type: i32) -> Result<Option<Vec<u8>>> {
        let cached = store.demon_icon_path(r#type);
        let run = || -> std::io::Result<Option<Vec<u8>>> {
            if cached.mem_is_file() {
                return Ok(Some(crate::data::memfs::read(&cached)?));
            }
            let Some((name, folder)) = data.devil_icon_file(r#type).map_err(std::io::Error::other)? else { return Ok(None) };
            // the client's folder: the running game's, else the one remembered from before (ItemIcons.ClientDir)
            let dir = item_icons::client_dir(store, pid);
            let tga_path = dir.unwrap_or_default().join("Interface").join(folder).join(format!("{name}.tga"));
            if !tga_path.mem_is_file() {
                return Ok(None);
            }
            let Some(png) = tga::to_png(&crate::data::memfs::read(&tga_path)?) else { return Ok(None) };
            if let Some(parent) = Path::new(&cached).parent() {
                crate::data::memfs::create_dir_all(parent)?;
            }
            crate::data::memfs::write(&cached, &png)?;
            Ok(Some(png))
        };
        // catch (IOException or UnauthorizedAccessException or ...) { return null; }
        Ok(run().unwrap_or(None))
    }
}

/// The learned assists and the Mitama set boost as last read (C# `SeenProgress(At, Assists, MitamaBoost)`; the time is only in the file).
#[derive(Debug, Clone, PartialEq)]
pub struct SeenProgress {
    pub assists: Option<Vec<i32>>,
    pub mitama_boost: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demon() -> DemonRecord {
        DemonRecord {
            address: 1058211668,
            flags: 49,
            name: "Cait Sith".into(),
            r#type: 10549,
            level: 1,
            object_id: 2181028,
            hp: 218,
            max_hp: 218,
            mp: 72,
            max_mp: 72,
            live_value: vec![36, 25, 27, 15, 35, 29, 0, 0, 0, 0, 0, 0, 70, 55, 48, 38, 0, 0, 0, 25, 12],
            live_bonus: vec![14; 21],
            growth_type: 86,
            reunion: vec![0; 12],
            mitama_type: 3,
            mitama_rank: 0,
            mitama_reunion: vec![0, 1, 2, 3, 250],
            mitama_sets_shown: vec![false, true],
            skills: vec![7, 109, 251, 0, 0, 0, 0, 0],
            acquired: vec![2, 6, 51],
            soul_points: 0,
            force_values: Some(vec![0; 20]),
            force_stack: None,
            equipment: Some(vec![0; 4]),
            familiarity: None,
            planned: None,
        }
    }

    #[test]
    fn pack_is_the_csharp_text() {
        let s = DigitalizeSave::new(Some("2026-11-23T22:34:36".into()), false, demon(), Some(vec![5, 8]), true);
        let p = s.pack();
        assert!(p.starts_with(r#"{"TakenAt":"2026-11-23T22:34:36","DigitalizedWhenTaken":false,"Demon":{"Address":1058211668,"Flags":49,"Name":"Cait Sith","Type":10549,"#));
        assert!(p.contains(r#""MitamaReunion":"AAECA/o=","MitamaSetsShown":[false,true],"#));
        assert!(p.contains(r#""ForceStack":null,"Equipment":[0,0,0,0],"Familiarity":null,"Summoned":false,"Loaded":true},"Assists":[5,8],"MitamaBoost":true}"#));
        assert_eq!(DigitalizeSave::unpack(&p), Some(s));
    }

    #[test]
    fn planned_demon_reads_the_page_record() {
        let v = json!({ "name": "Specter", "type": 10336, "level": 120, "growthType": 86, "reunion": [9, 3, -2],
            "mitamaType": 2, "mitamaRank": 40, "mitamaSlots": [1, 32, 300], "planned": [false, true], "skills": [7, 0, 109], "equipment": [5] });
        let d = planned_demon(&v).unwrap();
        assert_eq!((d.r#type, d.level, d.growth_type, d.mitama_type, d.mitama_rank), (10336, 99, 86, 2, 12));
        assert_eq!(d.reunion, [9, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!((d.mitama_reunion.len(), d.mitama_reunion[0], d.mitama_reunion[1], d.mitama_reunion[2]), (96, 1, 32, 127));
        assert_eq!(d.planned.as_ref().map(|p| (p.len(), p[0], p[1], p[2])), Some((96, false, true, false)));
        assert_eq!((d.skills.len(), d.acquired.clone()), (8, vec![7, 109]));
        assert_eq!((d.equipment, d.force_stack), (Some(vec![5, 0, 0, 0]), Some(vec![0; 8])));
        assert_eq!(planned_demon(&json!({ "name": "No type" })), None);
        assert_eq!(planned_demon(&json!([1, 2])), None);
    }

    #[test]
    fn unpack_handles_bad_text() {
        assert_eq!(DigitalizeSave::unpack(""), None);
        assert_eq!(DigitalizeSave::unpack("  "), None);
        assert_eq!(DigitalizeSave::unpack("{not json"), None);
    }

    #[test]
    fn base64_roundtrip() {
        for n in 0..8 {
            let v: Vec<u8> = (0..n).map(|i| (i * 37 + 5) as u8).collect();
            assert_eq!(base64_decode(&base64(&v)).unwrap(), v);
        }
        assert!(base64_decode("abc").is_none());
    }
}

/// The character's own six base stats (STR, MAG, VIT, INT, SPD, LUCK: base + bonus) from the last reading
/// (cache\last-stats.json, saved only when not digitalized); `None` when there is none yet.
fn own_stats(store: &Store) -> Option<[i32; 6]> {
    let path = store.last_stats_path();
    if !path.exists() {
        return None;
    }
    let last = json::load(path).ok()?;
    let pairs: Vec<i32> = json::arr(last.at("pairs")).map(|p| json::int(Some(p))).collect();
    if pairs.len() < 12 {
        return None;
    }
    Some(std::array::from_fn(|i| pairs[i * 2].wrapping_add(pairs[i * 2 + 1])))
}
