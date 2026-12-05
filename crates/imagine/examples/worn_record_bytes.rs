//! Prints the raw bytes of every worn item's record (all copies found), whatever its flags word says. Read only.
//!
//!   cargo run --release -p imagine --example worn_record_bytes -- <character>
//!
//! Output goes to the console only (it holds memory contents: never paste it into a log, an issue or a commit).

use imagine::game::client_reader as cr;
use imagine::memory::GameMemory;

fn main() -> imagine::Result<()> {
    let name = std::env::args().nth(1).unwrap_or_default();
    let proc = cr::find_client(&name)?;
    let mem = GameMemory::new(proc.id())?;
    let recs = match cr::raw_worn_records(&mem) {
        Ok(r) => r,
        Err(e) => {
            println!("not read: {e}");
            return Ok(());
        }
    };
    for r in &recs {
        let u32at = |o: usize| u32::from_le_bytes([r.bytes[o], r.bytes[o + 1], r.bytes[o + 2], r.bytes[o + 3]]);
        let words: Vec<String> = (0..16).map(|i| format!("{:08X}", u32at(i * 4))).collect();
        println!("{} (item {}) @{:08X}", cr::SLOT_NAMES[r.slot], r.item, r.address);
        println!("   words +0..+60: {}", words.join(" "));
        println!(
            "   +12 u16 {} / u16 {}; bytes +16..+23: {:02X?}; +26 tarot {} +28 soul {}; mods {:?}; basic {} special {}; fuse {:?}",
            u32at(12) & 0xFFFF,
            u32at(12) >> 16,
            &r.bytes[16..24],
            i16::from_le_bytes([r.bytes[26], r.bytes[27]]),
            i16::from_le_bytes([r.bytes[28], r.bytes[29]]),
            (0..5).map(|i| u16::from_le_bytes([r.bytes[30 + i * 2], r.bytes[31 + i * 2]])).collect::<Vec<_>>(),
            u32at(44) as i32,
            u32at(48) as i32,
            &r.bytes[52..55]
        );
    }
    println!("{} record(s)", recs.len());
    Ok(())
}
