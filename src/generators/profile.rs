#![allow(non_snake_case)]
use super::common::parse_master_utc_date;
use super::timeline::master_timestamp;
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub fn versionHash() -> String {
    hex::encode(Sha256::digest(include_bytes!("profile.rs")))
}

fn titleArt(id: u32) -> String {
    // Heroic Legend names are a separate layer indexed by character, including 0000 for the template.
    if (700000..710000).contains(&id) {
        return format!("/art/ui/titles/heroes/{:04}.webp", id - 700000);
    }

    format!("/art/ui/titles/{id}.webp")
}

fn trophyArt(id: u32, original: bool, track: u32) -> String {
    if original {
        return format!("/art/races/trophies/{id}.webp");
    }

    format!("/art/races/trophies/tracks/{track}.webp")
}

pub fn catalog(db: &Connection, jp: Option<&Connection>) -> Result<Value> {
    let titles = rows(
        db,
        r#"
        SELECT t."index", t.text, requirement.text, h.rank
        FROM text_data t
        LEFT JOIN text_data requirement ON requirement.category = 66 AND requirement."index" = t."index"
        LEFT JOIN honor_data h ON h.id = t."index"
        WHERE t.category = 65 ORDER BY t."index"
    "#,
        |row| {
            let id = row.get::<_, u32>(0)?;
            Ok(json!({
                "id": id,
                "art": titleArt(id),
                "name": row.get::<_, String>(1)?,
                "goal": row.get::<_, Option<String>>(2)?,
                "rank": row.get::<_, Option<u32>>(3)?
            }))
        },
    )?;

    let trophies = rows(
        db,
        r#"
        SELECT t.trophy_id, name.text, venue.text, c.distance, c.ground, r.grade / 100, r.thumbnail_id,
               t.original_flag, c.race_track_id
        FROM race_trophy t
        JOIN race_instance i ON i.id = t.race_instance_id
        JOIN race r ON r.id = i.race_id
        JOIN race_course_set c ON c.id = r.course_set
        JOIN text_data name ON name.category = 28 AND name."index" = i.id
        LEFT JOIN text_data venue ON venue.category = 35 AND venue."index" = c.race_track_id
        WHERE t.id = (SELECT MIN(other.id) FROM race_trophy other WHERE other.trophy_id = t.trophy_id)
        ORDER BY t.trophy_id
    "#,
        |row| {
            let mut trophy = course(row)?;
            trophy["grade"] = row.get::<_, u32>(5)?.into();
            trophy["banner"] = row.get::<_, u32>(6)?.into();
            trophy["art"] = trophyArt(row.get(0)?, row.get(7)?, row.get(8)?).into();
            Ok(trophy)
        },
    )?;

    let meetings = meetingCatalog(db, None)?;
    let meetingsJp = match jp {
        Some(jp) => meetingCatalog(jp, Some(db))?,
        None => Vec::new(),
    };

    let mut daily =
        db.prepare("SELECT id FROM mission_data WHERE mission_type IN (1, 13) ORDER BY id")?;
    let routine = daily
        .query_map([], |row| row.get::<_, u32>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut competitions = competitionPeriods(db, "global")?;
    if let Some(jp) = jp {
        competitions.extend(competitionPeriods(jp, "jp")?);
    }

    Ok(json!({
        "titles": titles,
        "trophies": trophies,
        "meetings": meetings,
        "meetingsJp": meetingsJp,
        "routineDailies": routine,
        "competitions": competitions
    }))
}

fn meetingCatalog(db: &Connection, global: Option<&Connection>) -> Result<Vec<Value>> {
    // Shared cups and tracks can use Global labels, but each server supplies its own courses.
    let mut labels = BTreeMap::new();
    if let Some(global) = global {
        let mut query = global.prepare(
            "SELECT category, [index], text FROM text_data WHERE category IN (35, 206) AND text <> ''",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let category: u32 = row.get(0)?;
            let id: u32 = row.get(1)?;
            labels.insert((category, id), row.get::<_, String>(2)?);
        }
    }

    rows(
        db,
        r#"
        SELECT name."index", name.text, venue.text, c.distance, c.ground, c.race_track_id
        FROM text_data name
        LEFT JOIN champions_race_condition cond ON cond.champions_id = name."index" AND cond.round_id = 0
        LEFT JOIN race_instance i ON i.id = cond.race_instance_id
        LEFT JOIN race r ON r.id = i.race_id
        LEFT JOIN race_course_set c ON c.id = r.course_set
        LEFT JOIN text_data venue ON venue.category = 35 AND venue."index" = c.race_track_id
        WHERE name.category = 206 ORDER BY name."index"
    "#,
        |row| {
            let mut meeting = course(row)?;
            if let Some(name) = labels.get(&(206, row.get(0)?)) {
                meeting["name"] = json!(name);
            }

            let track = row.get::<_, Option<u32>>(5)?;
            if let Some(venue) = track.and_then(|id| labels.get(&(35, id))) {
                meeting["venue"] = json!(venue);
            }

            Ok(meeting)
        },
    )
}

fn competitionPeriods(db: &Connection, region: &str) -> Result<Vec<Value>> {
    let mut periods = Vec::new();
    for (kind, table, sql) in [
        (
            "cm",
            "champions_round_schedule",
            "SELECT champions_id, round, MIN(start_date), MAX(end_date)
             FROM champions_round_schedule
             WHERE champions_id > 0 AND round BETWEEN 0 AND 3
               AND start_date > 0 AND end_date >= start_date
             GROUP BY champions_id, round ORDER BY champions_id, round",
        ),
        (
            "loh",
            "heroes_stage_schedule",
            "SELECT heroes_id, stage, MIN(start_date), MAX(end_date)
             FROM heroes_stage_schedule
             WHERE heroes_id > 0 AND stage BETWEEN 0 AND 2
               AND start_date > 0 AND end_date >= start_date
             GROUP BY heroes_id, stage ORDER BY heroes_id, stage",
        ),
    ] {
        let available: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )?;
        if !available {
            continue;
        }

        let mut query = db.prepare(sql)?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let start = master_timestamp(row.get(2)?)?.timestamp_millis();
            // The final second of each round or stage is playable in full.
            let end = master_timestamp(row.get(3)?)?.timestamp_millis() + 999;

            periods.push(json!({
                "kind": kind,
                "id": row.get::<_, u32>(0)?,
                "region": region,
                "phase": row.get::<_, u8>(1)?,
                "start": start,
                "end": end
            }));
        }
    }

    Ok(periods)
}

fn rows(
    db: &Connection,
    sql: &str,
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
) -> Result<Vec<Value>> {
    let mut query = db.prepare(sql)?;
    let records = query.query_map([], map)?.collect::<rusqlite::Result<_>>()?;
    Ok(records)
}

fn course(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, u32>(0)?,
        "name": row.get::<_, String>(1)?,
        "venue": row.get::<_, Option<String>>(2)?,
        "distance": row.get::<_, Option<u32>>(3)?,
        "ground": row.get::<_, Option<u32>>(4)?
    }))
}

pub fn missions(db: &Connection) -> Result<Vec<Value>> {
    // Recurring club and daily tasks have their own types. Event dailies keep their dated IDs.
    let mut query = db.prepare(r#"
        SELECT m.id, m.mission_type, m.condition_num, label.text, m.start_date, m.end_date,
               m.item_category, m.item_id, m.item_num, reward.text, outfit.chara_id, item.id
        FROM mission_data m
        LEFT JOIN text_data label ON label.category = 67 AND label."index" = m.id
        LEFT JOIN text_data reward ON reward."index" = m.item_id AND reward.category =
            CASE m.item_category WHEN 51 THEN 75 WHEN 55 THEN 65 WHEN 70 THEN 14 WHEN 102 THEN 113 ELSE 23 END
        LEFT JOIN dress_data outfit ON m.item_category = 70 AND outfit.id = m.item_id
        LEFT JOIN item_data item ON item.id = m.item_id AND item.item_category = m.item_category
        WHERE m.mission_type NOT IN (1, 13)
        ORDER BY m.id
    "#)?;

    let mut rows = query.query([])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let id = row.get::<_, u32>(0)?;
        let name = row
            .get::<_, String>(3)
            .with_context(|| format!("Missing name for mission {id}"))?;
        let start = parse_master_utc_date(&row.get::<_, String>(4)?)?.timestamp_millis();
        // Master data stores the last playable second, the client uses an exclusive end.
        let end = parse_master_utc_date(&row.get::<_, String>(5)?)?.timestamp_millis() + 1000;
        ensure!(start < end, "Invalid dates for mission {id}");

        let category = row.get::<_, u32>(6)?;
        let reward = row.get::<_, u32>(7)?;
        let art = match category {
            51 => Some(format!("/art/support-cards/{reward}/half.webp")),
            55 => Some("/art/items/55001.webp".to_owned()),
            70 => row
                .get::<_, Option<u32>>(10)?
                .map(|chara| format!("/art/characters/{chara}/icon.webp")),
            102 => Some(format!("/art/umas/{reward}/portrait.webp")),
            _ => row
                .get::<_, Option<u32>>(11)?
                .map(|item| format!("/art/items/{item:05}.webp")),
        };

        // Older sites validate the original art paths and still use them as fallbacks.
        let icon = match category {
            55 => Some(titleArt(reward)),
            70 => row
                .get::<_, Option<u32>>(10)?
                .map(|chara| format!("/art/umas/{chara}-{reward}/dress.webp")),
            102 => Some(format!("/art/items/pieces/{reward}.webp")),
            _ => None,
        };

        result.push(json!({
            "id": id, "type": row.get::<_, u32>(1)?, "goal": row.get::<_, u32>(2)?,
            "name": name, "start": start, "end": end,
            "reward": {
                "category": category, "id": reward, "quantity": row.get::<_, u32>(8)?,
                "name": row.get::<_, Option<String>>(9)?, "art": art, "icon": icon
            }
        }));
    }

    ensure!(!result.is_empty(), "Empty Global mission catalog");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cupMaster() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE text_data(category INTEGER, [index] INTEGER, text TEXT);
             CREATE TABLE champions_race_condition(champions_id INTEGER, round_id INTEGER, race_instance_id INTEGER);
             CREATE TABLE race_instance(id INTEGER, race_id INTEGER);
             CREATE TABLE race(id INTEGER, course_set INTEGER);
             CREATE TABLE race_course_set(id INTEGER, race_track_id INTEGER, distance INTEGER, ground INTEGER);
             INSERT INTO champions_race_condition VALUES (1, 0, 10), (1, 1, 10);
             INSERT INTO race_instance VALUES (10, 20);
             INSERT INTO race VALUES (20, 30);
             INSERT INTO race_course_set VALUES (30, 10006, 2400, 1);",
        )?;
        Ok(db)
    }

    #[test]
    fn globalCatalogKeepsOneEntryPerCupIncludingNamesWithoutCourses() -> Result<()> {
        let global = cupMaster()?;
        global.execute_batch(
            "INSERT INTO text_data VALUES (206, 1, 'Taurus Cup'), (206, 2, 'Gemini Cup'), (35, 10006, 'Tokyo');",
        )?;

        let cups = meetingCatalog(&global, None)?;

        assert_eq!(
            cups,
            vec![
                json!({"id":1, "name":"Taurus Cup", "venue":"Tokyo", "distance":2400, "ground":1}),
                json!({"id":2, "name":"Gemini Cup", "venue":null, "distance":null, "ground":null})
            ]
        );
        Ok(())
    }

    #[test]
    fn jpCatalogUsesLocalCoursesAndFallsBackToLocalLabels() -> Result<()> {
        let global = cupMaster()?;
        global.execute_batch(
            "INSERT INTO text_data VALUES (206, 1, 'Taurus Cup'), (35, 10006, 'Tokyo');",
        )?;
        let jp = cupMaster()?;
        jp.execute_batch(
            "INSERT INTO text_data VALUES (206, 1, 'Taurus JP'), (35, 10006, 'Tokyo JP'),
                (206, 45, 'DIRT'), (35, 10203, 'Del Mar JP');
             INSERT INTO champions_race_condition VALUES (45, 0, 11);
             INSERT INTO race_instance VALUES (11, 21);
             INSERT INTO race VALUES (21, 31);
             INSERT INTO race_course_set VALUES (31, 10203, 2000, 2);",
        )?;

        let cups = meetingCatalog(&jp, Some(&global))?;

        assert_eq!(
            cups,
            vec![
                json!({"id":1, "name":"Taurus Cup", "venue":"Tokyo", "distance":2400, "ground":1}),
                json!({"id":45, "name":"DIRT", "venue":"Del Mar JP", "distance":2000, "ground":2})
            ]
        );
        Ok(())
    }

    #[test]
    fn meetingPeriodsKeepSignupAndMergeFinalStepsInUtc() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE champions_round_schedule(
                champions_id INTEGER, round INTEGER, round_detail INTEGER,
                start_date INTEGER, end_date INTEGER
            );
            INSERT INTO champions_round_schedule VALUES
                (22, 3, 3, 1795730400, 1795816799),
                (22, 0, 0, 1794952800, 1795298399),
                (22, 3, 1, 1795644000, 1795687199),
                (22, 3, 2, 1795687200, 1795730399);",
        )?;

        let periods = competitionPeriods(&db, "global")?;

        assert_eq!(
            periods,
            vec![
                json!({"kind":"cm", "id":22, "region":"global", "phase":0,
                    "start":1794952800000_i64, "end":1795298399999_i64}),
                json!({"kind":"cm", "id":22, "region":"global", "phase":3,
                    "start":1795644000000_i64, "end":1795816799999_i64})
            ]
        );
        Ok(())
    }

    #[test]
    fn leaguePeriodsIgnoreInvalidStepsBeforeMergingByStage() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE heroes_stage_schedule(
                heroes_id INTEGER, stage INTEGER, stage_step INTEGER,
                start_date INTEGER, end_date INTEGER
            );
            INSERT INTO heroes_stage_schedule VALUES
                (15, 1, 1, 1779418800, 1779937199),
                (15, 1, 2, 1779937200, 1779944399),
                (15, 1, 3, 0, 1779944400),
                (15, 2, 1, 1779944400, 1779944399),
                (15, 3, 1, 1779944400, 1780016399);",
        )?;

        let periods = competitionPeriods(&db, "jp")?;

        assert_eq!(
            periods,
            vec![json!({"kind":"loh", "id":15, "region":"jp", "phase":1,
                "start":1779418800000_i64, "end":1779944399999_i64})]
        );
        Ok(())
    }

    #[test]
    fn olderMastersCanOmitBothScheduleTables() -> Result<()> {
        let db = Connection::open_in_memory()?;
        assert!(competitionPeriods(&db, "global")?.is_empty());
        Ok(())
    }

    fn missionData() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("
            CREATE TABLE mission_data(id INTEGER, mission_type INTEGER, condition_num INTEGER,
                start_date TEXT, end_date TEXT, item_category INTEGER, item_id INTEGER, item_num INTEGER);
            CREATE TABLE text_data(category INTEGER, [index] INTEGER, text TEXT);
            CREATE TABLE item_data(id INTEGER, item_category INTEGER);
            CREATE TABLE dress_data(id INTEGER, chara_id INTEGER);
            INSERT INTO mission_data VALUES
                (1, 1, 1, '', '', 90, 43, 1),
                (2, 13, 1, '', '', 90, 43, 1),
                (3, 5, 1, '2025/07/06 22:00:00', '2025/7/7 14:59:59', 102, 101401, 2),
                (4, 3, 2, '2017/7/1 1:00:00', '2050/01/01 4:59:59', 90, 43, 30);
            INSERT INTO text_data VALUES
                (67, 3, 'Daily: Complete a Career playthrough'),
                (67, 4, 'Complete 2 Career playthroughs'),
                (23, 43, 'Carats'),
                (4, 101401, 'Trainee name'),
                (113, 101401, 'El Condor Pasa Star Piece');
            INSERT INTO item_data VALUES (43, 90);
        ")?;
        Ok(db)
    }

    #[test]
    fn eventDailiesUseTheFullUtcWindowAndRoutineTasksAreExcluded() -> Result<()> {
        let data = missions(&missionData()?)?;
        assert_eq!(data.len(), 2);
        assert_eq!(data[0]["id"], 3);
        assert_eq!(data[0]["start"], 1751839200000_i64);
        assert_eq!(data[0]["end"], 1751900400000_i64);
        Ok(())
    }

    #[test]
    fn titlesAndTrophiesUseTheGameIdentifiers() {
        assert_eq!(titleArt(100101), "/art/ui/titles/100101.webp");
        assert_eq!(titleArt(700000), "/art/ui/titles/heroes/0000.webp");
        assert_eq!(titleArt(701001), "/art/ui/titles/heroes/1001.webp");
        assert_eq!(
            trophyArt(1001, true, 10005),
            "/art/races/trophies/1001.webp"
        );
        assert_eq!(
            trophyArt(2001, false, 10008),
            "/art/races/trophies/tracks/10008.webp"
        );
    }

    #[test]
    fn rewardsUseTheCorrectTextCategoryAndArtFamily() -> Result<()> {
        let db = missionData()?;
        let data = missions(&db)?;
        assert_eq!(data[0]["reward"]["name"], "El Condor Pasa Star Piece");
        assert_eq!(data[0]["reward"]["art"], "/art/umas/101401/portrait.webp");
        assert_eq!(data[1]["reward"]["art"], "/art/items/00043.webp");
        assert_eq!(data[1]["reward"]["quantity"], 30);
        assert_eq!(data[0]["reward"]["icon"], "/art/items/pieces/101401.webp");
        assert!(data[1]["reward"]["icon"].is_null());

        db.execute(
            "UPDATE mission_data SET item_category=55, item_id=100101 WHERE id=4",
            [],
        )?;
        let title = missions(&db)?;
        assert_eq!(title[1]["reward"]["icon"], "/art/ui/titles/100101.webp");
        assert_eq!(title[1]["reward"]["art"], "/art/items/55001.webp");

        db.execute(
            "UPDATE mission_data SET item_category=51, item_id=30062 WHERE id=4",
            [],
        )?;
        let card = missions(&db)?;
        assert_eq!(
            card[1]["reward"]["art"],
            "/art/support-cards/30062/half.webp"
        );

        db.execute(
            "UPDATE mission_data SET item_category=70, item_id=901001 WHERE id=4",
            [],
        )?;
        db.execute("INSERT INTO dress_data VALUES(901001,1001)", [])?;
        let outfit = missions(&db)?;
        assert_eq!(outfit[1]["reward"]["art"], "/art/characters/1001/icon.webp");
        assert_eq!(
            outfit[1]["reward"]["icon"],
            "/art/umas/1001-901001/dress.webp"
        );
        Ok(())
    }
}
