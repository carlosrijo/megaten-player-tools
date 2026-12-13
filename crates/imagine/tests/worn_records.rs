//! A worn item whose own record (or tooltip) wasn't read must not take the others down with it, and must still be on the
//! Gear page. The reader side (finding the records in memory) is tested in `game::client_reader`; this is what the saved
//! snapshot and the page data do with a partial read.

use std::path::PathBuf;
use std::sync::Arc;

use imagine::build::csv::CsvTable;
use imagine::build::dashboard::Dashboard;
use imagine::context::Context;
use imagine::data::game_data::GameData;
use imagine::data::store::Store;
use imagine::game::WornItem;
use imagine::game::client_reader::SLOT_NAMES;
use indexmap::IndexMap;

fn temp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("imagine-worn-records-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn record(id: i32) -> WornItem {
    WornItem { id, tarot: 0, soul: 0, basic: 0, special: 0, mods: vec![0; 5], fuse: vec![0; 3], durability: 5, max_durability: 10 }
}

/// What the Gear page lists: (slot, item id) of every "item" row.
fn pieces(rows: &[serde_json::Map<String, serde_json::Value>]) -> Vec<(String, i64)> {
    rows.iter()
        .filter(|r| r.get("kind").and_then(|k| k.as_str()) == Some("item"))
        .map(|r| (r["slot"].as_str().unwrap_or_default().to_string(), r["item_id"].as_i64().unwrap_or(0)))
        .collect()
}

#[test]
fn the_gear_page_lists_every_worn_piece_whatever_was_read_of_it() {
    let dir = temp("gear-page");
    let store = Store::new(&dir);
    let data = Arc::new(GameData::new().without_sealed_data());
    let ctx = Arc::new(Context::new(Store::new(&dir), Arc::clone(&data)));
    let dash = Dashboard::new(Arc::clone(&ctx));

    // three worn pieces: Weapon (a record), Ring (nothing read: no record, no tooltip), Face (a tooltip only)
    let mut ids = vec![0; 15];
    ids[0] = 1201;
    ids[2] = 2625;
    ids[6] = 1202;
    let mut texts = vec![String::new(); 15];
    texts[6] = "Some Mask\nType: Face".to_string();
    let mut details: Vec<Option<WornItem>> = vec![None; 15];
    details[0] = Some(record(1201));
    store.save_tooltips(&ids, &texts, None, None, Some(&details), 98).unwrap();

    let mut row = IndexMap::new();
    for (k, name) in SLOT_NAMES.iter().enumerate() {
        let name = if *name == "COMP" { "Comp" } else { name };
        row.insert(format!("Gear: {name}"), if ids[k] > 0 { format!("Item {}", ids[k]) } else { "(empty)".to_string() });
    }
    let table = CsvTable { columns: row.keys().cloned().collect(), rows: vec![row] };

    let (gear, _) = dash.build_gear(&table).unwrap();
    assert_eq!(
        pieces(&gear),
        vec![("Weapon".to_string(), 1201), ("Ring".to_string(), 2625), ("Face".to_string(), 1202)],
        "a worn piece with neither record nor tooltip dropped out of the Gear page"
    );
    // the one without anything read has no tooltip and no bonuses: the page says so
    let ring = gear.iter().find(|r| r["item_id"] == 2625).unwrap();
    assert!(ring["tip"].is_null());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A soul infused piece (its basic features or its characteristics come from another item) is marked "si" on its gear
/// row, as the game marks its icon; a piece that is all its own is not; a piece whose record wasn't read says nothing.
#[test]
fn a_soul_infused_piece_is_marked_on_its_gear_row() {
    let dir = temp("soul-infused");
    let store = Store::new(&dir);
    let data = Arc::new(GameData::new().without_sealed_data());
    let ctx = Arc::new(Context::new(Store::new(&dir), Arc::clone(&data)));
    let dash = Dashboard::new(Arc::clone(&ctx));

    let mut ids = vec![0; 15];
    ids[0] = 1201; // Weapon: basic features from another item
    ids[2] = 2625; // Ring: characteristics from another item
    ids[6] = 1202; // Face: both its own (its own id, and "none")
    ids[9] = 1203; // Back: no record read
    let texts = vec![String::new(); 15];
    let mut details: Vec<Option<WornItem>> = vec![None; 15];
    details[0] = Some(WornItem { basic: 2625, ..record(1201) });
    details[2] = Some(WornItem { special: 1201, ..record(2625) });
    details[6] = Some(WornItem { basic: 1202, special: -1, ..record(1202) });
    store.save_tooltips(&ids, &texts, None, None, Some(&details), 98).unwrap();

    let mut row = IndexMap::new();
    for (k, name) in SLOT_NAMES.iter().enumerate() {
        let name = if *name == "COMP" { "Comp" } else { name };
        row.insert(format!("Gear: {name}"), if ids[k] > 0 { format!("Item {}", ids[k]) } else { "(empty)".to_string() });
    }
    let table = CsvTable { columns: row.keys().cloned().collect(), rows: vec![row] };

    let (gear, _) = dash.build_gear(&table).unwrap();
    let si = |id: i64| gear.iter().find(|r| r["item_id"] == id).unwrap().get("si").cloned();
    assert_eq!(si(1201), Some(serde_json::json!(true)), "basic features from another item: soul infused");
    assert_eq!(si(2625), Some(serde_json::json!(true)), "characteristics from another item: soul infused");
    assert_eq!(si(1202), Some(serde_json::json!(false)), "its own id and none: not soul infused");
    assert_eq!(si(1203), None, "no record read: the row says nothing about soul infusion");
    let _ = std::fs::remove_dir_all(&dir);
}
