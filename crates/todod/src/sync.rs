//! Everything an app's main screen shows, in one reply (`GET /sync`).

use anyhow::Result;
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use thunderhead::agenda::Agenda;
use thunderhead::clock;
use thunderhead::db::{Db, Filter, Task};
use thunderhead::timeparse::FORMAT;

pub fn sync(db: &Db, now: NaiveDateTime) -> Result<Value> {
    let agenda = Agenda::today(db, now)?;
    let open = db.list(&Filter {
        status: Some("open".into()),
        ..Default::default()
    })?;
    // A daily task still open from yesterday is overdue, and today's is listed
    // too, but only the first can be finished yet.
    let actionable = |t: &Task| open.iter().any(|o| o.id == t.id && o.due_at == t.due_at);
    let items = |tasks: &mut dyn Iterator<Item = &Task>| -> Vec<Value> {
        tasks.map(|t| item(t, actionable(t))).collect()
    };
    let tomorrow = format!("{} 24:00", now.date());
    let mut later: Vec<&Task> = open
        .iter()
        .filter(|t| t.due_at.as_ref().is_some_and(|d| *d > tomorrow))
        .collect();
    later.sort_by(|a, b| a.due_at.cmp(&b.due_at));
    let finished: Vec<Value> = agenda
        .over
        .iter()
        .map(|(t, due, outcome)| {
            let mut v = item(t, false);
            v["due_at"] = json!(due);
            v["outcome"] = json!(outcome);
            v
        })
        .collect();
    Ok(json!({
        // Wall-clock times in the server's zone: show them as they are.
        "now": now.format(FORMAT).to_string(),
        "time_zone": clock::zone_name(),
        "overdue": items(&mut agenda.overdue.iter()),
        "today": items(&mut agenda.ahead.iter()),
        "upcoming": items(&mut later.into_iter()),
        "undated": items(&mut agenda.undated.iter()),
        "finished_today": finished,
    }))
}

fn item(t: &Task, actionable: bool) -> Value {
    json!({
        "id": t.id,
        "title": t.title,
        "notes": t.notes,
        "due_at": t.due_at,
        "repeat": t.repeat,
        "repeat_text": t.repeat_text(),
        "category": t.category,
        // Whether this is the occurrence Done and Skip act on.
        "actionable": actionable,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_appears_where_it_belongs() {
        let db = Db::open(":memory:").unwrap();
        let mut pills = db.add("Pills", Some("2026-12-24 21:00"), None).unwrap();
        pills.repeat = Some("FREQ=DAILY;INTERVAL=1;BYHOUR=21;BYMINUTE=0;DTSTART=2026-12-24".into());
        db.save(&pills).unwrap();
        db.add("Tonight", Some("2026-12-25 20:00"), None).unwrap();
        db.add("Midnight", Some("2026-12-26 00:00"), None).unwrap();
        db.add("Someday", None, None).unwrap();
        let mut done = db.add("Done", Some("2026-12-25 08:00"), None).unwrap();
        done.status = "done".into();
        db.save(&done).unwrap();

        let now = NaiveDateTime::parse_from_str("2026-12-25 10:00", FORMAT).unwrap();
        let s = sync(&db, now).unwrap();
        let titles = |key: &str| -> Vec<(String, bool)> {
            let list = s[key].as_array().unwrap().iter();
            list.map(|i| (i["title"].as_str().unwrap().into(), i["actionable"] == true))
                .collect()
        };
        assert_eq!(titles("overdue"), [("Pills".into(), true)]);
        assert_eq!(
            titles("today"),
            [("Tonight".into(), true), ("Pills".into(), false)]
        );
        assert_eq!(titles("upcoming"), [("Midnight".into(), true)]);
        assert_eq!(titles("undated"), [("Someday".into(), true)]);
        assert_eq!(titles("finished_today"), [("Done".into(), false)]);
        assert_eq!(s["now"], "2026-12-25 10:00");
    }
}
