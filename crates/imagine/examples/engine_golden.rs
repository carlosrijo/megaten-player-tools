//! The engine's golden outputs and timings: everything the calculation engine gives the character pages (rebuild ->
//! dash\*.json) and the Build Planner (init, catalog, simulate, share codes, the demon list), for every saved
//! character and for builds with no base, written to one folder so two versions of the engine can be compared byte
//! for byte. Each character runs on a fresh copy of its folder (nothing of the source is written).
//!
//!   engine_golden <data folder> <out folder> [--decoded <smt-decoded\server folder>] [--repeat N] [--full] [--only <name>|_blank]
//!
//! <out>\manifest.tsv: every output's SHA-256 and length (compare two runs' manifests); --full also writes the outputs
//! themselves to <out>\outputs\. <out>\timings.json: how long each phase took (the fastest of --repeat runs in this
//! process, default 1: for timings, run the process several times instead, so no cache warmed by one run speeds up the
//! next).
//! --decoded also builds the Gear Database twice (public and with the sealed data), the other big user of item effects.
#![allow(clippy::too_many_lines)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use imagine::build::pipeline::{BlankSets, Pipeline};
use imagine::data::game_data::GameData;
use imagine::data::store::Store;
use serde_json::{Value, json};

type R<T> = imagine::Result<T>;

struct Out {
    dir: Option<PathBuf>,
    /// --full: the outputs themselves too, not only their hashes
    full: bool,
    /// every output: its SHA-256 and length (manifest.tsv)
    manifest: BTreeMap<String, String>,
    times: BTreeMap<String, f64>,
}

impl Out {
    fn write(&mut self, rel: &str, text: &str) {
        use sha2::Digest;
        let hash: String = sha2::Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        self.manifest.insert(rel.to_string(), format!("{hash}\t{}", text.len()));
        if let (true, Some(d)) = (self.full, &self.dir) {
            let p = d.join("outputs").join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
    }
    fn time<T>(&mut self, what: &str, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let r = f();
        *self.times.entry(what.to_string()).or_default() += t.elapsed().as_secs_f64() * 1000.0;
        r
    }
}

fn copy_dir(from: &Path, to: &Path, skip: &[&str]) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if skip.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
            continue;
        }
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(&name), &[]);
        } else {
            std::fs::copy(&p, to.join(&name)).unwrap();
        }
    }
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or(Value::Null)
}

/// Every n-th of a list, at most `max` of them (spread over the whole list).
fn spread<T: Clone>(list: &[T], max: usize) -> Vec<T> {
    if list.len() <= max {
        return list.to_vec();
    }
    (0..max).map(|i| list[i * list.len() / max].clone()).collect()
}

fn result_text(r: R<String>) -> String {
    match r {
        Ok(t) => t,
        Err(e) => format!("ERROR: {e:#}"),
    }
}

/// The planner on one pipeline: init, the 15 catalogs, and builds that change one thing at a time.
fn planner(o: &mut Out, tag: &str, who: &str, pipe: &Pipeline, init_args: Option<&Value>) {
    let init = o.time("planner init", || result_text(pipe.sim.init(init_args)));
    o.write(&format!("{tag}/init.json"), &init);
    let init_v = parse(&init);
    let base_build = init_v["build"].clone();
    let with = |extra: Value| {
        let mut spec = json!({ "slots": base_build["slots"].clone(), "points": base_build["points"].clone() });
        if let (Some(s), Some(a)) = (spec.as_object_mut(), init_args.and_then(Value::as_object)) {
            for (k, v) in a {
                s.insert(k.clone(), v.clone());
            }
        }
        if let (Some(s), Some(e)) = (spec.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                s.insert(k.clone(), v.clone());
            }
        }
        spec
    };

    let mut runs: Vec<(String, Value)> = vec![("base".into(), with(json!({})))];
    for slot in 0..15 {
        let cat = o.time("planner catalog", || result_text(pipe.sim.catalog(slot, init_args)));
        o.write(&format!("{tag}/catalog-{slot:02}.json"), &cat);
        let cat = parse(&cat);
        let items: Vec<Value> = cat["items"].as_array().cloned().unwrap_or_default();
        let tarot: Vec<Value> = cat["tarot"].as_array().cloned().unwrap_or_default();
        let soul: Vec<Value> = cat["soul"].as_array().cloned().unwrap_or_default();
        let mods: Vec<Vec<Value>> = cat["mods"].as_array().map(|a| a.iter().map(|m| m.as_array().cloned().unwrap_or_default()).collect()).unwrap_or_default();
        let crystals = spread(&tarot, 4).into_iter().zip(spread(&soul, 4).into_iter().chain(std::iter::repeat(Value::Null)));
        let crystals: Vec<(Value, Value)> = crystals.collect();
        for (i, it) in spread(&items, 8).iter().enumerate() {
            let (t, s) = crystals.get(i % crystals.len().max(1)).cloned().unwrap_or((Value::Null, Value::Null));
            let mut piece = json!({ "id": it["id"], "tarot": t["id"], "soul": s["id"] });
            if !mods.is_empty() {
                piece["mods"] = Value::Array(mods.iter().map(|m| m.get(i % m.len().max(1)).map_or(json!(0), |x| x["id"].clone())).collect());
            }
            let mut slots = base_build["slots"].clone();
            if let Some(a) = slots.as_array_mut() {
                if a.len() > slot as usize {
                    a[slot as usize] = piece;
                }
            }
            runs.push((format!("slot{slot:02}-{i}"), with(json!({ "slots": slots }))));
        }
        // the slot left empty
        let mut slots = base_build["slots"].clone();
        if let Some(a) = slots.as_array_mut() {
            if a.len() > slot as usize {
                a[slot as usize] = Value::Null;
            }
        }
        runs.push((format!("slot{slot:02}-empty"), with(json!({ "slots": slots }))));
    }
    // expertise: each one at 0, raised a lot, and to the most
    for d in init_v["expertise"].as_array().cloned().unwrap_or_default() {
        let id = d["id"].to_string();
        let now = base_build["points"][&id].as_i64().unwrap_or(0);
        for (k, v) in [("zero", 0), ("up", now + 25_000), ("max", 10_000_000)] {
            let mut pts = base_build["points"].clone();
            if !pts.is_object() {
                pts = json!({});
            }
            pts[&id] = json!(v);
            runs.push((format!("exp{id}-{k}"), with(json!({ "points": pts }))));
        }
    }
    // the digitalize demon: none, and each demon seen
    runs.push(("demon-none".into(), with(json!({ "demon": "" }))));
    if init_args.is_none() {
        let demons = o.time("comp demons", || pipe.comp_demons(who, false).map(|l| Value::Array(l.iter().map(|d| d.to_value()).collect())));
        let demons = demons.unwrap_or(Value::Null);
        o.write(&format!("{tag}/comp-demons.json"), &serde_json::to_string_pretty(&demons).unwrap());
        for d in spread(demons.as_array().map(Vec::as_slice).unwrap_or(&[]), 12) {
            if let Some(k) = d["key"].as_str() {
                runs.push((format!("demon-{}", k.replace([':', '/', '\\'], "_")), with(json!({ "demon": k }))));
            }
        }
    }

    let mut index = String::new();
    for (name, spec) in &runs {
        let r = o.time("planner simulate", || result_text(pipe.sim.run(Some(spec))));
        o.write(&format!("{tag}/run/{name}.json"), &r);
        index.push_str(name);
        index.push('\n');
    }
    o.write(&format!("{tag}/runs.txt"), &index);

    // share codes: made from a few of the builds, and read back
    for (name, spec) in runs.iter().step_by(25) {
        let code = o.time("planner share", || result_text(pipe.sim.share(Some(spec))));
        let back = parse(&code)["code"].as_str().map(|c| o.time("planner share", || result_text(pipe.sim.import(Some(&json!({ "code": c }))))));
        o.write(&format!("{tag}/share/{name}.txt"), &format!("{code}\n{}", back.unwrap_or_default()));
    }
}

fn run(data_dir: &Path, out: &mut Out, decoded: Option<&str>, only: Option<&str>) -> R<()> {
    let tmp = std::env::temp_dir().join(format!("engine-golden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let chars: Value = serde_json::from_str(std::fs::read_to_string(data_dir.join("characters.json"))?.trim_start_matches('\u{feff}'))?;
    let data = out.time("game data", || Arc::new(GameData::new()));

    let mut rubito_dir: Option<PathBuf> = None;
    for c in chars.as_array().cloned().unwrap_or_default() {
        let name = c["Name"].as_str().unwrap_or("?").to_string();
        let src = data_dir.join(c["Dir"].as_str().unwrap_or("."));
        let dir = tmp.join(&name);
        copy_dir(&src, &dir, &["characters", "logs", "_csv", "_backup"]);
        let csv_src = PathBuf::from(c["Csv"].as_str().unwrap_or(""));
        let csv = dir.join("stats.csv");
        if csv_src.is_file() {
            std::fs::copy(&csv_src, &csv)?;
        }
        if rubito_dir.is_none() {
            rubito_dir = Some(dir.clone());
        }
        if only.is_some_and(|o| o != name) {
            continue;
        }
        let pipe = Pipeline::new(dir.clone(), Some(Arc::clone(&data)), None, None);

        // the character pages: dash\*.json from the spreadsheet and the saved files
        let counts = out.time("rebuild", || pipe.rebuild(&csv.to_string_lossy()));
        out.write(&format!("{name}/rebuild.txt"), &format!("{counts:?}"));
        if let Ok(rd) = std::fs::read_dir(dir.join("dash")) {
            let mut files: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
            files.sort();
            for f in files {
                out.write(&format!("{name}/dash/{}", f.file_name().unwrap().to_string_lossy()), &std::fs::read_to_string(&f)?);
            }
        }
        let check = out.time("planner self-check", || pipe.sim.self_check());
        out.write(&format!("{name}/self-check.txt"), &format!("{check:?}"));
        planner(out, &name, &name, &pipe, None);
    }

    // builds with no base: the set table from the first character's saved snapshot
    if let Some(rd) = rubito_dir.filter(|_| only.is_none_or(|o| o == "_blank")) {
        let sets_store = Store::new(&rd);
        let blank_sets: BlankSets = Box::new(move || if sets_store.set_table_path().exists() { sets_store.load_set_table() } else { Ok(None) });
        let blank = Pipeline::new(rd.join("characters").join("_blank"), Some(Arc::clone(&data)), Some(blank_sets), Some(Store::new(&rd)));
        for level in [1, 45, 99] {
            for align in ["LAW", "NEUTRAL", "CHAOS"] {
                planner(out, &format!("_blank/{level}-{align}"), "", &blank, Some(&json!({ "base": "", "level": level, "alignment": align })));
            }
        }
    }

    if let Some(dec) = decoded.filter(|_| only.is_none()) {
        for (tag, d) in [("gear-db-public", Arc::new(GameData::new().without_sealed_data())), ("gear-db-sealed", Arc::new(GameData::new()))] {
            let f = tmp.join(format!("{tag}.json"));
            out.time("gear db", || imagine::build::gear_db::build(d, dec, None, &f.to_string_lossy(), None, None, None))?;
            out.write(&format!("{tag}.json"), &std::fs::read_to_string(&f)?);
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

fn main() -> R<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |name: &str| args.iter().position(|a| a == &format!("--{name}")).and_then(|i| args.get(i + 1)).cloned();
    let (Some(data), Some(out_dir)) = (args.first(), args.get(1)) else {
        eprintln!("usage: engine_golden <data folder> <out folder> [--decoded <folder>] [--repeat N] [--full]");
        std::process::exit(2);
    };
    let repeat: usize = opt("repeat").and_then(|r| r.parse().ok()).unwrap_or(1).max(1);
    let out_dir = PathBuf::from(out_dir);
    let _ = std::fs::remove_dir_all(out_dir.join("outputs"));
    let mut best: BTreeMap<String, f64> = BTreeMap::new();
    for i in 0..repeat {
        // every run starts from nothing (a new process would too): game data is read again
        let mut o = Out { dir: (i == 0).then(|| out_dir.clone()), full: args.iter().any(|a| a == "--full"), manifest: BTreeMap::new(), times: BTreeMap::new() };
        let t = Instant::now();
        run(Path::new(data), &mut o, opt("decoded").as_deref(), opt("only").as_deref())?;
        o.times.insert("total".into(), t.elapsed().as_secs_f64() * 1000.0);
        if i == 0 {
            std::fs::create_dir_all(&out_dir)?;
            std::fs::write(out_dir.join("manifest.tsv"), o.manifest.iter().map(|(k, v)| format!("{k}\t{v}\n")).collect::<String>())?;
        }
        for (k, v) in o.times {
            let e = best.entry(k).or_insert(f64::MAX);
            *e = e.min(v);
        }
        eprintln!("run {} done", i + 1);
    }
    let text = serde_json::to_string_pretty(&best.iter().map(|(k, v)| (k.clone(), (v * 10.0).round() / 10.0)).collect::<BTreeMap<_, _>>())?;
    std::fs::write(out_dir.join("timings.json"), &text)?;
    println!("{text}");
    Ok(())
}
