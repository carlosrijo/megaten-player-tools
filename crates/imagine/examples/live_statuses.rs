//! Prints the status effects on the own character (id, the game's name, length, expiry, raw node bytes). Read only.
//!
//!   cargo run --release -p imagine --example live_statuses -- <character>
//!
//! Output goes to the console only (it holds memory contents: never paste it into a log, an issue or a commit).

use imagine::game::client_reader as cr;
use imagine::game::demon_reader as dr;
use imagine::memory::GameMemory;

fn main() -> imagine::Result<()> {
    let name = std::env::args().nth(1).unwrap_or_default();
    let proc = cr::find_client(&name)?;
    let mem = GameMemory::new(proc.id())?;
    let Some(own) = dr::find_own_at(&mem) else {
        println!("own character not found");
        return Ok(());
    };
    let Some(list) = dr::read_statuses(&mem, own) else {
        println!("status map not read");
        return Ok(());
    };
    for s in &list {
        let words: Vec<String> = s.raw.chunks(4).map(|c| format!("{:08X}", u32::from_le_bytes([c[0], c[1], c[2], c[3]]))).collect();
        println!(
            "{:>6} {:<40} len {:>10} exp {:>10.1}   {}",
            s.id,
            imagine::data::game_data::status_name(s.id).unwrap_or_default(),
            s.duration,
            s.expiry,
            words.join(" ")
        );
    }
    println!("{} status(es)", list.len());
    Ok(())
}
