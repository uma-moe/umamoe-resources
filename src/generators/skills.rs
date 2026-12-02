use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const SKILL_NAME_CATEGORY: i64 = 47;
const SKILL_DESCRIPTION_CATEGORY: i64 = 48;

#[derive(Debug, Clone)]
struct DbSkill {
    skill_id: i64,
    rarity: i64,
    name: Option<String>,
    description: Option<String>,
    base_cost: Option<i64>,
    disp_order: Option<i64>,
    conditions: String,
    icon: String,
}

pub fn generate(connection: &Connection) -> Result<Value> {
    let db_skills = load_db_skills(connection)?;
    let (unique_skill_ids, inherited_skill_ids) = load_unique_skill_ids(connection)?;
    let mut character_skill_ids = load_character_skill_ids(connection)?;
    let evolves_from = loadSkillUpgrades(connection, &mut character_skill_ids)?;
    let support_skill_ids = load_support_skill_ids(connection)?;
    let mut entries = Vec::with_capacity(db_skills.len());

    for skill in db_skills.values() {
        let mut entry = serde_json::Map::new();
        entry.insert("id".to_string(), Value::Null);
        entry.insert("skill_id".to_string(), Value::from(skill.skill_id));
        entry.insert("card_id".to_string(), Value::Null);
        entry.insert("rarity".to_string(), Value::from(skill.rarity));
        entry.insert(
            "name".to_string(),
            Value::String(
                skill
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("Skill_{}", skill.skill_id)),
            ),
        );
        if let Some(description) = &skill.description {
            entry.insert(
                "description".to_string(),
                Value::String(description.clone()),
            );
        }
        if let Some(base_cost) = skill.base_cost {
            entry.insert("base_cost".to_string(), Value::from(base_cost));
        }
        if let Some(disp_order) = skill.disp_order {
            entry.insert("disp_order".to_string(), Value::from(disp_order));
        }
        if unique_skill_ids.contains(&skill.skill_id)
            || inherited_skill_ids.contains(&skill.skill_id)
        {
            entry.insert("unique".to_string(), Value::Bool(true));
        }
        if inherited_skill_ids.contains(&skill.skill_id) {
            entry.insert("inherited".to_string(), Value::Bool(true));
        }
        if !skill.conditions.is_empty() {
            entry.insert(
                "conditions".to_string(),
                Value::String(skill.conditions.clone()),
            );
        }
        if let Some(base_skill_id) = evolves_from.get(&skill.skill_id) {
            entry.insert("evolves_from".to_string(), Value::from(*base_skill_id));
        }
        if let Some(character_ids) = character_skill_ids.get(&skill.skill_id) {
            entry.insert(
                "character_ids".to_string(),
                Value::Array(character_ids.iter().copied().map(Value::from).collect()),
            );
        }
        if let Some(support_card_ids) = support_skill_ids.get(&skill.skill_id) {
            entry.insert(
                "support_card_ids".to_string(),
                Value::Array(support_card_ids.iter().copied().map(Value::from).collect()),
            );
        }
        entry.insert("icon".to_string(), Value::String(skill.icon.clone()));
        entries.push(Value::Object(entry));
    }

    Ok(Value::Array(entries))
}

fn load_db_skills(connection: &Connection) -> Result<BTreeMap<i64, DbSkill>> {
    let mut statement = connection.prepare(
        r#"
        SELECT
            sd.id,
            sd.rarity,
            sd.condition_1,
            sd.icon_id,
            name.text,
            description.text,
            need.need_skill_point,
            sd.disp_order
        FROM skill_data sd
        LEFT JOIN text_data name
            ON name.category = ? AND name."index" = sd.id
        LEFT JOIN text_data description
            ON description.category = ? AND description."index" = sd.id
        LEFT JOIN single_mode_skill_need_point need
            ON need.id = sd.id
        ORDER BY sd.id
        "#,
    )?;
    let rows = statement.query_map(
        params![SKILL_NAME_CATEGORY, SKILL_DESCRIPTION_CATEGORY],
        |row| {
            let skill_id = row.get::<_, i64>(0)?;
            let icon_id = row.get::<_, i64>(3)?;
            Ok((
                skill_id,
                DbSkill {
                    skill_id,
                    rarity: row.get(1)?,
                    conditions: row.get(2)?,
                    icon: format!("utx_ico_skill_{}.webp", icon_id),
                    name: row.get(4)?,
                    description: row.get(5)?,
                    base_cost: row.get(6)?,
                    disp_order: row.get(7)?,
                },
            ))
        },
    )?;

    let mut skills = rows
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()
        .map_err(anyhow::Error::from)?;

    let mut text_statement = connection.prepare(
        r#"
        SELECT
            name."index",
            name.text,
            description.text,
            need.need_skill_point
        FROM text_data name
        LEFT JOIN text_data description
            ON description.category = ? AND description."index" = name."index"
        LEFT JOIN single_mode_skill_need_point need
            ON need.id = name."index"
        WHERE name.category = ?
        ORDER BY name."index"
        "#,
    )?;
    let text_rows = text_statement.query_map(
        params![SKILL_DESCRIPTION_CATEGORY, SKILL_NAME_CATEGORY],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        },
    )?;

    for row in text_rows {
        let (skill_id, name, description, base_cost) = row?;
        skills
            .entry(skill_id)
            .and_modify(|skill| {
                skill.name = Some(name.clone());
                skill.description = description.clone();
                if base_cost.is_some() {
                    skill.base_cost = base_cost;
                }
            })
            .or_insert_with(|| DbSkill {
                skill_id,
                rarity: if skill_id >= 100_000_000 { 6 } else { 1 },
                name: Some(name),
                description,
                base_cost,
                disp_order: None,
                conditions: String::new(),
                icon: "utx_ico_skill_10011.webp".to_string(),
            });
    }

    Ok(skills)
}

fn load_unique_skill_ids(connection: &Connection) -> Result<(BTreeSet<i64>, BTreeSet<i64>)> {
    let mut statement = connection.prepare(
        r#"
        SELECT id, unique_skill_id_1, unique_skill_id_2
        FROM skill_data
        WHERE unique_skill_id_1 > 0 OR unique_skill_id_2 > 0
        ORDER BY id
        "#,
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;

    let mut unique_skill_ids = BTreeSet::new();
    let mut inherited_skill_ids = BTreeSet::new();
    for row in rows {
        let (inherited_skill_id, primary_unique_skill_id, secondary_unique_skill_id) = row?;
        inherited_skill_ids.insert(inherited_skill_id);
        if primary_unique_skill_id > 0 {
            unique_skill_ids.insert(primary_unique_skill_id);
        }
        if secondary_unique_skill_id > 0 {
            unique_skill_ids.insert(secondary_unique_skill_id);
        }
    }

    Ok((unique_skill_ids, inherited_skill_ids))
}

fn load_character_skill_ids(connection: &Connection) -> Result<BTreeMap<i64, BTreeSet<i64>>> {
    let mut statement = connection.prepare(
        r#"
        SELECT c.id, s.skill_id
        FROM card_data c
        JOIN available_skill_set s
            ON s.available_skill_set_id = c.available_skill_set_id
        WHERE s.skill_id > 0
        ORDER BY s.skill_id, c.id
        "#,
    )?;
    let rows = statement.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
    let mut skill_ids = BTreeMap::<i64, BTreeSet<i64>>::new();
    for row in rows {
        let (card_id, skill_id) = row?;
        skill_ids.entry(skill_id).or_default().insert(card_id);
    }
    Ok(skill_ids)
}

fn load_support_skill_ids(connection: &Connection) -> Result<BTreeMap<i64, BTreeSet<i64>>> {
    let mut statement = connection.prepare(
        r#"
        SELECT sc.id, ss.skill_id1, ss.skill_id2, ss.skill_id3, ss.skill_id4, ss.skill_id5,
               ss.skill_id6, ss.skill_id7, ss.skill_id8, ss.skill_id9, ss.skill_id10
        FROM support_card_data sc
        JOIN skill_set ss
            ON ss.id = sc.skill_set_id
        ORDER BY sc.id
        "#,
    )?;
    let rows = statement.query_map([], |row| {
        let support_card_id = row.get::<_, i64>(0)?;
        let mut skill_ids = Vec::new();
        for column in 1..=10 {
            let skill_id = row.get::<_, i64>(column)?;
            if skill_id > 0 {
                skill_ids.push(skill_id);
            }
        }
        Ok((support_card_id, skill_ids))
    })?;

    let mut support_skill_ids = BTreeMap::<i64, BTreeSet<i64>>::new();
    for row in rows {
        let (support_card_id, skill_ids) = row?;
        for skill_id in skill_ids {
            support_skill_ids
                .entry(skill_id)
                .or_default()
                .insert(support_card_id);
        }
    }
    Ok(support_skill_ids)
}

fn hasTable(connection: &Connection, table: &str) -> Result<bool> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![table],
        |row| row.get(0),
    )?;
    Ok(exists)
}

/// Maps evolved skills to their base skill ID and records owning cards on `character_skill_ids`.
/// Older masters predate the upgrade tables, so each table is read only when present.
fn loadSkillUpgrades(
    connection: &Connection,
    character_skill_ids: &mut BTreeMap<i64, BTreeSet<i64>>,
) -> Result<BTreeMap<i64, i64>> {
    let mut evolves_from = BTreeMap::new();

    if hasTable(connection, "skill_upgrade_description")? {
        let mut statement = connection.prepare(
            r#"
            SELECT u.card_id, u.skill_id, a.skill_id
            FROM skill_upgrade_description u
            LEFT JOIN card_data c
                ON c.id = u.card_id
            LEFT JOIN available_skill_set a
                ON a.available_skill_set_id = c.available_skill_set_id
               AND a.need_rank = u.rank
            WHERE u.skill_id > 0
            ORDER BY u.skill_id, u.card_id
            "#,
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?;
        for row in rows {
            let (card_id, skill_id, base_skill_id) = row?;
            if card_id > 0 {
                character_skill_ids
                    .entry(skill_id)
                    .or_default()
                    .insert(card_id);
            }
            if let Some(base_skill_id) = base_skill_id.filter(|id| *id > 0) {
                evolves_from.entry(skill_id).or_insert(base_skill_id);
            }
        }
    }

    if hasTable(connection, "skill_upgrade_speciality")? {
        let mut statement = connection.prepare(
            r#"
            SELECT skill_id, base_skill_id
            FROM skill_upgrade_speciality
            WHERE skill_id > 0 AND base_skill_id > 0
            ORDER BY skill_id
            "#,
        )?;
        let rows =
            statement.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
        for row in rows {
            let (skill_id, base_skill_id) = row?;
            evolves_from.entry(skill_id).or_insert(base_skill_id);
        }
    }

    if hasTable(connection, "skill_upgrade_succession_skill")? {
        let mut statement = connection.prepare(
            r#"
            SELECT card_id, skill_id, base_skill_id
            FROM skill_upgrade_succession_skill
            WHERE skill_id > 0
            ORDER BY skill_id, card_id
            "#,
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (card_id, skill_id, base_skill_id) = row?;
            if card_id > 0 {
                character_skill_ids
                    .entry(skill_id)
                    .or_default()
                    .insert(card_id);
            }
            if base_skill_id > 0 {
                evolves_from.entry(skill_id).or_insert(base_skill_id);
            }
        }
    }

    Ok(evolves_from)
}

#[cfg(test)]
mod tests {
    use super::generate;
    use rusqlite::Connection;

    fn baseSchema(connection: &Connection) {
        connection
            .execute_batch(
                r#"
                CREATE TABLE skill_data (
                    id INTEGER PRIMARY KEY,
                    rarity INTEGER,
                    condition_1 TEXT,
                    icon_id INTEGER,
                    disp_order INTEGER,
                    unique_skill_id_1 INTEGER DEFAULT 0,
                    unique_skill_id_2 INTEGER DEFAULT 0
                );
                CREATE TABLE text_data (
                    category INTEGER,
                    "index" INTEGER,
                    text TEXT
                );
                CREATE TABLE single_mode_skill_need_point (
                    id INTEGER PRIMARY KEY,
                    need_skill_point INTEGER
                );
                CREATE TABLE card_data (
                    id INTEGER PRIMARY KEY,
                    available_skill_set_id INTEGER
                );
                CREATE TABLE available_skill_set (
                    available_skill_set_id INTEGER,
                    skill_id INTEGER,
                    need_rank INTEGER
                );
                CREATE TABLE support_card_data (
                    id INTEGER PRIMARY KEY,
                    skill_set_id INTEGER
                );
                CREATE TABLE skill_set (
                    id INTEGER PRIMARY KEY,
                    skill_id1 INTEGER DEFAULT 0,
                    skill_id2 INTEGER DEFAULT 0,
                    skill_id3 INTEGER DEFAULT 0,
                    skill_id4 INTEGER DEFAULT 0,
                    skill_id5 INTEGER DEFAULT 0,
                    skill_id6 INTEGER DEFAULT 0,
                    skill_id7 INTEGER DEFAULT 0,
                    skill_id8 INTEGER DEFAULT 0,
                    skill_id9 INTEGER DEFAULT 0,
                    skill_id10 INTEGER DEFAULT 0
                );
                "#,
            )
            .unwrap();
    }

    #[test]
    fn emitsCharacterIdsAndEvolvesFromForEvolvedSkills() {
        let connection = Connection::open_in_memory().unwrap();
        baseSchema(&connection);
        connection
            .execute_batch(
                r#"
                CREATE TABLE skill_upgrade_description (
                    id INTEGER PRIMARY KEY,
                    card_id INTEGER,
                    rank INTEGER,
                    skill_id INTEGER
                );
                INSERT INTO card_data VALUES (100101, 100101);
                INSERT INTO available_skill_set VALUES (100101, 201351, 3);
                INSERT INTO single_mode_skill_need_point VALUES (201351, 180);
                INSERT INTO skill_data VALUES
                    (201351, 2, 'running_style==2', 20022, 2080, 0, 0),
                    (100101111, 6, 'running_style==2', 20026, 20800, 0, 0);
                INSERT INTO text_data VALUES
                    (47, 201351, 'Gourmand'),
                    (47, 100101111, 'Gluttonous Ruler'),
                    (47, 100202111, 'Upcoming Evo');
                INSERT INTO skill_upgrade_description VALUES (100101111, 100101, 3, 100101111);
                "#,
            )
            .unwrap();

        let skills = generate(&connection).unwrap();
        let list = skills.as_array().unwrap();
        let evo = list
            .iter()
            .find(|entry| entry["skill_id"] == 100101111)
            .unwrap();
        assert_eq!(evo["rarity"], 6);
        assert_eq!(evo["evolves_from"], 201351);
        assert_eq!(evo["character_ids"], serde_json::json!([100101]));
        assert!(evo.get("base_cost").is_none());

        let upcoming = list
            .iter()
            .find(|entry| entry["skill_id"] == 100202111)
            .unwrap();
        assert_eq!(upcoming["rarity"], 6);
    }

    #[test]
    fn generatesWithoutUpgradeTablesOnLegacyMasters() {
        let connection = Connection::open_in_memory().unwrap();
        baseSchema(&connection);
        connection
            .execute_batch(
                r#"
                INSERT INTO skill_data VALUES (200351, 2, 'always==1', 20022, 1000, 0, 0);
                INSERT INTO text_data VALUES (47, 200351, 'Swinging Maestro');
                "#,
            )
            .unwrap();

        let skills = generate(&connection).unwrap();
        let list = skills.as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["skill_id"], 200351);
        assert!(list[0].get("evolves_from").is_none());
    }
}
