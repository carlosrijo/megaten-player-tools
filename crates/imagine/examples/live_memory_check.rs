//! Checks that Capture live's whole read (a snapshot, the effects, a rebuild) stays in memory: runs it inside a
//! data::memfs overlay and prints what the page would get, so the caller can compare the files before and after.
//!
//!   cargo run --release -p imagine --example live_memory_check -- <character> <data folder> <csv>

use imagine::build::pipeline::Pipeline;
use imagine::data::memfs;

fn main() -> imagine::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let (name, data, csv) = (&a[1], &a[2], &a[3]);
    if !imagine::data::config::use_data_dir(std::path::Path::new(data)) {
        anyhow::bail!("--data could not be applied");
    }
    let overlay = memfs::Overlay::new();
    let _mem = memfs::enter(overlay.clone());
    let pipe = Pipeline::new(data, None, None, None);
    let t = std::time::Instant::now();
    let (r, ranks) = pipe.take_snapshot(name, csv, false)?;
    pipe.capture_live_effects(name)?;
    pipe.rebuild(csv)?;
    println!("snapshot + effects + rebuild in memory: {} ms, stats from {}, level {}, {ranks} ranked", t.elapsed().as_millis(), r.source, r.level);
    // what a gear change costs now: the quick read and the trimmed recalculation (twice: the second is the steady case)
    for round in 0..2 {
        let _shared = imagine::memory::share_sweeps();
        let t = std::time::Instant::now();
        overlay.forget(std::path::Path::new(csv));
        pipe.live_snapshot(name, csv, true, &mut None)?;
        let read = t.elapsed().as_millis();
        let mut times = Vec::new();
        pipe.rebuild_some(csv, imagine::build::pipeline::RebuildParts::CHARACTER, &mut times)?;
        println!("gear change {round}: quick read {read} ms, recalculation {} ms", times.iter().map(|x| x.1).sum::<u128>());
    }
    // the recalculation's parts, timed (a second time: the first one also loads the reference tables)
    for round in 0..2 {
        let mut times = Vec::new();
        pipe.rebuild_some(csv, imagine::build::pipeline::RebuildParts::ALL, &mut times)?;
        println!("rebuild {round}: {}", times.iter().map(|(w, ms)| format!("{w} {ms}")).collect::<Vec<_>>().join(", "));
    }
    let rows = imagine::data::json::load(std::path::Path::new(data).join("dash").join("bonuses.json"))?;
    for b in ["Limit break chance", "Technical attack chance", "Technical attack power", "Long-range damage dealt"] {
        if let Some(r) = rows.as_array().and_then(|a| a.iter().find(|x| x["group"] == "Combat" && x["bonus"] == b)) {
            println!("  {b}: total {} (effects {})", r["total"], r["live"]);
        }
    }
    let snaps = imagine::data::json::load(std::path::Path::new(data).join("dash").join("snapshots.json"))?;
    println!("snapshots in memory: {} (the last one now)", snaps.as_array().map_or(0, Vec::len));
    println!("{} files kept in memory", overlay.len());
    // a 4th argument: where to put the effects the page would get (dash\live.json, from memory), for a preview
    if let Some(out) = a.get(4) {
        let live = memfs::read(std::path::Path::new(data).join("dash").join("live.json"))?;
        drop(_mem);
        std::fs::write(out, live)?;
        println!("effects written to {out}");
    }
    Ok(())
}
