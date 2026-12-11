//! Watches the own character's status effects: prints the game's frame clock and every effect whose node bytes
//! changed (or that came or went), every half second. Read only.
//!
//!   cargo run --release -p imagine --example status_watch -- <character> [seconds] [id,id,...]
//!
//! Output goes to the console only (it holds memory contents: never paste it into a log, an issue or a commit).

use imagine::game::client_reader as cr;
use imagine::game::demon_reader as dr;
use imagine::game::game_clock as rr;
use imagine::memory::GameMemory;
use std::collections::HashMap;

fn main() -> imagine::Result<()> {
    let mut args = std::env::args().skip(1);
    let name = args.next().unwrap_or_default();
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(120);
    let only: Vec<i32> = args.next().map(|s| s.split(',').filter_map(|x| x.parse().ok()).collect()).unwrap_or_default();
    let proc = cr::find_client(&name)?;
    let mem = GameMemory::new(proc.id())?;
    let Some(own) = dr::find_own_at(&mem) else {
        println!("own character not found");
        return Ok(());
    };
    let clock = rr::find_clock(&mem);
    let mut last: HashMap<i32, Vec<u8>> = HashMap::new();
    let start = std::time::Instant::now();
    while start.elapsed().as_secs() < secs {
        let frame = clock.and_then(|c| rr::clock_now(&mem, c)).unwrap_or(f64::NAN);
        if let Some(list) = dr::read_statuses(&mem, own) {
            let mut now: HashMap<i32, Vec<u8>> = HashMap::new();
            for s in &list {
                if !only.is_empty() && !only.contains(&s.id) {
                    continue;
                }
                if last.get(&s.id) != Some(&s.raw) {
                    let words: Vec<String> = s.raw.chunks(4).skip(3).map(|c| format!("{:08X}", u32::from_le_bytes([c[0], c[1], c[2], c[3]]))).collect();
                    println!(
                        "t {:>8.2} frame {:>9.2}  {:>5} {:<28} stack {:>2} len {:>6} exp {:>9.2} (exp-frame {:>7.2})  {}",
                        start.elapsed().as_secs_f64(),
                        frame,
                        s.id,
                        imagine::data::game_data::status_name(s.id).unwrap_or_default(),
                        s.stack,
                        s.duration,
                        s.expiry,
                        s.expiry as f64 - frame,
                        words.join(" ")
                    );
                }
                now.insert(s.id, s.raw.clone());
            }
            for id in last.keys().filter(|id| !now.contains_key(id)) {
                println!("t {:>8.2} frame {:>9.2}  {:>5} {:<28} GONE", start.elapsed().as_secs_f64(), frame, id, imagine::data::game_data::status_name(*id).unwrap_or_default());
            }
            last = now;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Ok(())
}
