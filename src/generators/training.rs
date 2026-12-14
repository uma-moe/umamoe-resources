#![allow(non_snake_case)]
use anyhow::{ensure, Result};
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub fn versionHash() -> String {
    hex::encode(Sha256::digest(include_bytes!("training.rs")))
}

pub fn catalog(global: &Connection, jp: Option<&Connection>) -> Result<Value> {
    let mut statement = global.prepare(
        r#"
        SELECT route.chara_id, goal.turn, name.text
        FROM single_mode_route route
        JOIN single_mode_route_race goal ON route.race_set_id = goal.race_set_id
        JOIN single_mode_program program ON program.id = goal.condition_id
        JOIN text_data name ON name.category = 28 AND name."index" = program.race_instance_id
        WHERE route.scenario_id = 0 AND goal.target_type = 1 AND goal.condition_type = 1
        ORDER BY route.chara_id, goal.turn, goal.id
    "#,
    )?;
    let goals = statement
        .query_map([], |row| {
            Ok(json!({
                "trainee": row.get::<_, u32>(0)?,
                "turn": row.get::<_, u32>(1)?,
                "name": row.get::<_, String>(2)?
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut statement = global
        .prepare(r#"SELECT "index", text FROM text_data WHERE category = 142 ORDER BY "index""#)?;
    let conditions = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, u32>(0)?.to_string(),
                row.get::<_, String>(1)?.into(),
            ))
        })?
        .collect::<rusqlite::Result<Map<String, Value>>>()?;

    Ok(json!({
        "goals":goals,
        "conditions":conditions,
        "global":supports(global)?,
        "jp":jp.map(supports).transpose()?
    }))
}

fn supports(db: &Connection) -> Result<Value> {
    let mut levels = db.prepare(
        "SELECT total_exp FROM support_card_level WHERE rarity=? AND level>0 ORDER BY level",
    )?;
    let mut thresholds = Vec::new();
    for rarity in 1..=3 {
        let values = levels
            .query_map([rarity], |row| row.get::<_, u32>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            !values.is_empty(),
            "Missing support levels for rarity {rarity}"
        );
        thresholds.push(values);
    }

    // Effect 19 controls the card's specialty weight. Unique bonuses unlock separately.
    let mut statement = db.prepare(
        "
        SELECT c.id, c.rarity, c.command_id,
            e.init, e.limit_lv5, e.limit_lv10, e.limit_lv15, e.limit_lv20, e.limit_lv25,
            e.limit_lv30, e.limit_lv35, e.limit_lv40, e.limit_lv45, e.limit_lv50,
            u.lv, u.type_0, u.value_0, u.value_0_1, u.value_0_2, u.type_1, u.value_1
        FROM support_card_data c
        LEFT JOIN support_card_effect_table e ON e.id=c.effect_table_id AND e.type=19
        LEFT JOIN support_card_unique_effect u ON u.id=c.unique_effect_id
        ORDER BY c.id
    ",
    )?;
    let mut rows = statement.query([])?;
    let mut cards = Map::new();
    while let Some(row) = rows.next()? {
        let id = row.get::<_, u32>(0)?;
        let command = row.get::<_, u32>(2)?;
        let facility = match command {
            101 => 0,
            105 => 1,
            102 => 2,
            103 => 3,
            106 => 4,
            _ => -1,
        };

        let mut anchors = Vec::new();
        for (index, level) in [1, 5, 10, 15, 20, 25, 30, 35, 40, 45, 50]
            .iter()
            .enumerate()
        {
            if let Some(value) = row.get::<_, Option<i32>>(3 + index)?.filter(|v| *v >= 0) {
                anchors.push([*level, value]);
            }
        }

        let primary = row.get::<_, Option<i32>>("type_0")?;
        let secondary = row.get::<_, Option<i32>>("type_1")?;
        let priority = match (primary, secondary) {
            (Some(19), _) => Some((0, row.get::<_, i32>("value_0")?)),
            (_, Some(19)) => Some((0, row.get::<_, i32>("value_1")?)),
            (Some(101), _) if row.get::<_, i32>("value_0_1")? == 19 => Some((
                row.get::<_, i32>("value_0")?,
                row.get::<_, i32>("value_0_2")?,
            )),
            _ => None,
        };
        let level = row.get::<_, Option<u32>>("lv")?;
        let unique = priority
            .map(|(bond, priority)| json!({"level":level, "bond":bond, "priority":priority}));
        let unsupported = primary == Some(122) && row.get::<_, i32>("value_0")? == 19;
        cards.insert(
            id.to_string(),
            json!({
                "rarity":row.get::<_, u32>(1)?,
                "facility":facility,
                "anchors":anchors,
                "unique":unique,
                "unsupported":unsupported
            }),
        );
    }

    ensure!(!cards.is_empty(), "Missing support cards");
    Ok(json!({"cards":cards, "thresholds":thresholds}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supportPriorityKeepsZeroAnchorsAndBondGatedBonuses() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("
            CREATE TABLE support_card_level(rarity, level, total_exp);
            INSERT INTO support_card_level VALUES (1,1,0),(2,1,0),(3,1,0),(3,2,100);
            CREATE TABLE support_card_data(id, rarity, command_id, effect_table_id, unique_effect_id);
            INSERT INTO support_card_data VALUES(30128,3,102,12,24);
            CREATE TABLE support_card_effect_table(id, type, init, limit_lv5, limit_lv10,
                limit_lv15, limit_lv20, limit_lv25, limit_lv30, limit_lv35, limit_lv40, limit_lv45, limit_lv50);
            INSERT INTO support_card_effect_table VALUES(12,19,0,-1,-1,-1,-1,-1,-1,-1,-1,-1,50);
            CREATE TABLE support_card_unique_effect(id,lv,type_0,value_0,value_0_1,value_0_2,type_1,value_1);
            INSERT INTO support_card_unique_effect VALUES(24,30,101,80,19,20,0,0);
        ")?;

        let region = supports(&db)?;
        let card = &region["cards"]["30128"];
        assert_eq!(card["facility"], 2);
        assert_eq!(card["anchors"], json!([[1, 0], [50, 50]]));
        assert_eq!(card["unique"], json!({"level":30,"bond":80,"priority":20}));
        assert_eq!(region["thresholds"][2], json!([0, 100]));
        Ok(())
    }
}
