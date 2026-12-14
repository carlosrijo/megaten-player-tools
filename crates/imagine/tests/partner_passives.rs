//! A summoned partner's passives that have only a stat table (correctTbl, no tokusei) reach the partner's rows of the Bonuses
//! page ("Your partner"). Evolve 4 (Limit Break chance +40, Limit Break power +40, Critical +340), Noble (Limit Break power
//! +20, and Technical Attack +10 through tokusei 870034) and Long-Range Booster X (long-range damage +50). A player gets them
//! by a barter with a demon (skill-db.json, `for: demon`), so they sit on the partner, not on the character. `summoner_effects`
//! used to read only the tokusei of a passive, so these never reached "Your partner".
//! Like w2_calc.rs, this needs the website content and the server's tokusei folders of data\config.json; without them it
//! returns early.

use std::path::Path;
use std::sync::Arc;

use imagine::build::dashboard::Dashboard;
use imagine::calc::digitalize::Digitalize;
use imagine::calc::item_effects::ItemEffects;
use imagine::context::Context;
use imagine::data::config;
use imagine::data::game_data::GameData;
use imagine::data::store::Store;
use imagine::game::DemonRecord;
use indexmap::IndexMap;
use serde_json::Value;

#[allow(dead_code)]
#[path = "../examples/w2dump.rs"]
mod w2dump;

/// Whether the website content, the server's tokusei XML and constants.xml of this machine are there.
fn external_data() -> bool {
    let c = config::current();
    let dir = |p: &Option<String>| p.as_deref().is_some_and(|p| Path::new(p).is_dir());
    let file = |p: &Option<String>| p.as_deref().is_some_and(|p| Path::new(p).is_file());
    let ok = dir(&c.website_content) && dir(&c.tokusei_xml) && file(&c.server_constants);
    if !ok {
        eprintln!("skipped: the website / server data folders of data\\config.json are not on this machine");
    }
    ok
}

/// Without the sealed data (imagine::data::pack), as in w2_calc.rs.
fn data() -> Arc<GameData> {
    Arc::new(GameData::new().without_sealed_data())
}

/// Rubito's Alilat (Lv93, Mitama Nigi), as the summoned-partner test in w2_calc.rs reads her.
fn alilat() -> DemonRecord {
    w2dump::demon_from_json(
        &serde_json::from_str::<Value>(
            r#"{"Address":468195892,"Flags":51,"Name":"Alilat","Type":10041,"Level":93,"ObjectId":2181027,"Hp":4874,"MaxHp":4874,"Mp":1779,"MaxMp":1779,"LiveValue":[143,198,117,142,124,97,0,0,0,0,0,0,178,160,219,225,0,0,0,88,53],"LiveBonus":[66,97,65,94,64,25,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"GrowthType":212,"Reunion":[4,1,4,4,4,0,4,1,4,4,0,7],"MitamaType":2,"MitamaRank":0,"MitamaReunion":"Jy4kKwAAAAAAAAAAAAAAADAiIiQAAAAAZGxvcAAAAAAMEBBGAAAAAAAAAAAAAAAAbW9oQwAAAAAAAAAAAAAAAAgODSYAAAAAJiEhQQAAAAAAAAAAAAAAAAAAAAAAAAAA","MitamaSetsShown":[false,true,false,false,false,false,false,false,false,true,false,false,false,false,false,true,false,false,true,false,false,false,false,false,false,false,false,true,false,false,false,false,true,false,false,false,false,true,false,false,false,false,false,false,false,false,false,false],"Skills":[5306,820,4,962,961,960,958,956],"Acquired":[305,507,508,5026,5027,5112,5114,5206,5307],"SoulPoints":2000,"ForceValues":[750684,330651,600248,575099,485786,444578,944528,203342,69288,25043,25236,10348,8604,12092,3991,71127,46417,4298,632363,10772],"ForceStack":[10144,10269,1298,10271,10283,10272,10118,10270],"Equipment":[0,0,0,0]}"#,
        )
        .unwrap(),
    )
}

#[test]
fn stat_table_passives_of_the_partner_reach_your_partner() {
    if !external_data() {
        return;
    }
    // Alilat with only the three passives under test: no force stack, no worn equipment
    let demon = DemonRecord { skills: vec![1104, 1105, 581], force_stack: None, equipment: None, ..alilat() };
    let d = data();
    let calc = Digitalize::new(Arc::clone(&d), ItemEffects::new(Arc::clone(&d), "NEUTRAL", 95, IndexMap::new()));
    let fx = calc.summoner_effects(&demon, false).unwrap();

    // each passive's stat table, as the partner's own values
    let values = |skill: i32| -> Vec<f64> {
        let mut v: Vec<f64> = fx.iter().filter(|e| e.skill_id == skill).map(|e| e.value.unwrap_or(0.0)).collect();
        v.sort_by(f64::total_cmp);
        v
    };
    assert_eq!(values(1104), vec![40.0, 40.0, 340.0], "Evolve 4: Limit Break chance, Limit Break power, Critical");
    assert_eq!(values(581), vec![50.0], "Long-Range Booster X: long-range damage");
    assert_eq!(values(1105), vec![10.0, 20.0], "Noble: Limit Break power, and the Technical Attack tokusei 870034");
    // the partner's own, counted as always, never the character's
    assert!(fx.iter().filter(|e| [1104, 1105, 581].contains(&e.skill_id)).all(|e| e.target == "partner" && e.cond == "always" && e.item == "Alilat (summoned)"));

    // in the Bonuses page: each of them is a part of "Your partner" rows (group "Partner") of its own bonus
    let dir = std::env::temp_dir().join(format!("imagine-partner-passives-test-{}", std::process::id()));
    let ctx = Arc::new(Context::new(Store::new(&dir), Arc::clone(&d)));
    let dash = Dashboard::new(ctx);
    let mut parts = Dashboard::summoner_parts_of(&fx);
    let rows = dash.bonus_rows(&mut parts, None).unwrap();
    let rows_of = |source: &str| -> Vec<String> {
        let mut names = Vec::new();
        for r in &rows {
            let hit = r["parts"].as_array().unwrap().iter().any(|p| p["source"] == source && p["kind"] == "skill");
            if hit {
                names.push(format!("{}/{}", r["group"].as_str().unwrap_or(""), r["bonus"].as_str().unwrap_or("")));
            }
        }
        names.sort();
        names
    };
    let evolve = rows_of("Evolve 4");
    let noble = rows_of("Noble");
    let lb_x = rows_of("Long-Range Booster X");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(evolve.len(), 3, "Evolve 4 rows: {evolve:?}");
    assert_eq!(noble.len(), 2, "Noble rows: {noble:?}");
    assert_eq!(lb_x.len(), 1, "Long-Range Booster X rows: {lb_x:?}");
    assert!(evolve.iter().chain(&noble).chain(&lb_x).all(|n| n.starts_with("Partner/")), "{evolve:?} {noble:?} {lb_x:?}");
}
