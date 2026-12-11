//! Times what Capture live does after a gear change (live.rs `live_update`): the quick snapshot
//! (`Pipeline::live_snapshot`) and the page data rebuild (`rebuild_some(CHARACTER)`), step by step, without the live
//! session (searching memory, as before 2026-12-11) and with it (what the capture already knows). Everything is written
//! in memory only (data::memfs), as in the app. The snapshot's own step times go to the log in <logdir>.
//!
//!   cargo run --release -p imagine --example live_timing -- <character dir> <name> <csv> <logdir> [rounds]

use imagine::build::pipeline::{Pipeline, RebuildParts};
use std::time::Instant;

fn main() -> imagine::Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (dir, name, csv, logs) = (&a[0], &a[1], &a[2], &a[3]);
    let rounds: usize = a.get(4).and_then(|s| s.parse().ok()).unwrap_or(3);
    imagine::diag::log::init(std::path::Path::new(logs), imagine::diag::log::Level::Debug, "live_timing");
    let _mem = imagine::data::memfs::enter(imagine::data::memfs::Overlay::new());
    let pipe = Pipeline::new(dir, None, None, None);
    let t = Instant::now();
    pipe.rebuild(csv)?;
    println!("first full rebuild (loads the game data; the app has it loaded already): {} ms", t.elapsed().as_millis());
    // the quick gear read must give exactly what the search gives
    {
        use imagine::game::client_reader as cr;
        let mem = imagine::memory::GameMemory::new(cr::find_client(name)?.id())?;
        let equips = cr::own_equipment_at(&mem);
        let mut cache = cr::GearRecordCache::default();
        let full = cr::live_gear(&mem);
        let first = cr::live_gear_known(&mem, &equips, &mut cache);
        let t = Instant::now();
        let again = cr::live_gear_known(&mem, &equips, &mut cache);
        println!("gear: search = first quick read {}, = cached quick read {} ({} ms)", full == first, full == again, t.elapsed().as_millis());
    }
    let mut session = None;
    let t = Instant::now();
    pipe.live_tick(name, &mut session)?;
    println!("live session found (once per capture): {} ms", t.elapsed().as_millis());
    for (label, with) in [("searching", false), ("with the session", true)] {
        for round in 1..=rounds {
            let _shared = imagine::memory::share_sweeps();
            let t = Instant::now();
            let mut none = None;
            pipe.live_snapshot(name, csv, true, if with { &mut session } else { &mut none })?;
            let snap = t.elapsed().as_millis();
            let mut times = Vec::new();
            let t = Instant::now();
            pipe.rebuild_some(csv, RebuildParts::CHARACTER, &mut times)?;
            let rebuild = t.elapsed().as_millis();
            let steps: Vec<String> = times.iter().map(|(w, ms)| format!("{w} {ms}")).collect();
            println!("{label}, round {round}: quick snapshot {snap} ms, rebuild {rebuild} ms ({})", steps.join(", "));
        }
    }
    Ok(())
}
