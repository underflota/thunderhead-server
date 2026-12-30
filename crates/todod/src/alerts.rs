//! The alert scheduler: once a minute, work out which tasks are overdue and
//! tell each channel according to its cadence.
//!
//! * **REPL**: alerts go to a hub that every connected `/alerts/stream`
//!   client listens to. Stateless: a line at each push point.
//! * **Events** are also announced ahead of time (`[alerts.events]`) everywhere.
//! * **iPhone and watch apps**: per device, a notification at each push point,
//!   nothing during quiet hours, and a summary each day and week. A
//!   notification can't be edited: each push replaces the task's previous one.
//!   When a task is finished, or its notification is swiped away on one device,
//!   the others are asked to remove theirs; the app also clears finished ones
//!   when it opens. The send log
//!   (thunderhead::channels) makes this survive restarts: a missed push is
//!   sent once, not as a burst.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{Datelike, NaiveDateTime, NaiveTime, Timelike, Weekday};
use thunderhead::agenda::{Agenda, Summary, Week};
use thunderhead::alerts::{Alert, Cadence, QuietHours, ago, early_point, overdue, upcoming};
use thunderhead::channels::SentAlert;
use thunderhead::clock;
use thunderhead::db::Db;
use thunderhead::devices::{Device, PushAddress};

use crate::config::Schedule;
use crate::push::{KEEP_CLEAR, MAX_CLEARS, Note, Push, Sent};

/// Fan-out of alerts to connected REPLs.
#[derive(Default)]
pub struct Hub {
    subscribers: Mutex<Vec<Sender<Alert>>>,
}

impl Hub {
    pub fn subscribe(&self) -> Receiver<Alert> {
        let (tx, rx) = channel();
        self.subscribers.lock().unwrap().push(tx);
        rx
    }

    pub fn publish(&self, alert: &Alert) {
        // Disconnected clients drop out here.
        self.subscribers
            .lock()
            .unwrap()
            .retain(|s| s.send(alert.clone()).is_ok());
    }
}

/// Current alerts (for a client that just connected).
pub fn current(db: &Db) -> Result<Vec<Alert>> {
    Ok(overdue(db, clock::now())?.iter().map(Alert::new).collect())
}

/// The iPhone and watch apps.
pub struct AppSide {
    pub push: Arc<dyn Push>,
    pub times: Times,
}

/// When a channel may push, from its `Schedule`.
#[derive(Clone)]
pub struct Times {
    pub cadence: Cadence,
    pub quiet: Option<QuietHours>,
    /// How many minutes ahead events are announced.
    pub before: Vec<i64>,
    /// When the day's summary goes out, if it does.
    pub summary_at: Option<NaiveTime>,
    pub week_summary_at: Option<(Weekday, NaiveTime)>,
}

impl Times {
    pub fn new(s: &Schedule, before: &[i64]) -> Result<Self> {
        Ok(Self {
            cadence: s.cadence.clone(),
            quiet: s.quiet()?,
            before: before.to_vec(),
            summary_at: s.summary()?,
            week_summary_at: s.week_summary()?,
        })
    }

    /// The cadence point to push for now, if one is owed: a missed push is
    /// sent once, and none go out in quiet hours.
    fn owed(&self, a: &Alert, log: Option<&SentAlert>, now: NaiveDateTime) -> Option<i64> {
        let point = if a.is_early() {
            early_point(a, &self.before, self.quiet)?
        } else {
            self.cadence.last_point(a.minutes)?
        };
        let new = log.is_none_or(|l| l.last_point < point);
        let quiet = self.quiet.is_some_and(|q| q.contains(now));
        (new && !quiet).then_some(point)
    }

    /// Runs `send` with the day's summary once a day at `summary_at`, and with
    /// the week's once a week. Those times were chosen, so quiet hours don't
    /// hold them. If `send` fails it is tried again the next minute.
    fn summaries(
        &self,
        db: &Db,
        channel: &str,
        now: NaiveDateTime,
        mut send: impl FnMut(&'static str, Summary) -> Result<()>,
    ) -> Result<()> {
        let today = now.date();
        let week_at = self.week_summary_at.filter(|(d, _)| *d == today.weekday());
        for (kind, at) in [
            ("summary", self.summary_at),
            ("week", week_at.map(|(_, at)| at)),
        ] {
            let Some(at) = at else { continue };
            let late = now - today.and_time(at);
            let limit = chrono::Duration::hours(SUMMARY_LATE_HOURS);
            if late < chrono::Duration::zero() || late > limit {
                continue;
            }
            let key = format!("{kind}:{channel}");
            let day = today.to_string();
            if db.get_state(&key)?.as_deref() == Some(day.as_str()) {
                continue;
            }
            let summary = match kind {
                "week" => {
                    let to_monday = (7 - today.weekday().num_days_from_monday()) % 7;
                    let monday = today + chrono::Duration::days(to_monday.into());
                    Week::starting(db, monday, now)?.summary()
                }
                _ => Agenda::today(db, now)?.summary(),
            };
            send(kind, summary)?;
            db.set_state(&key, &day)?;
            log!("{kind} sent to {channel}");
        }
        Ok(())
    }
}

/// How late the summary may be (todod was down, or just installed). After
/// that, the day is well under way and it is skipped.
const SUMMARY_LATE_HOURS: i64 = 4;

pub struct Scheduler {
    pub db: Db,
    pub hub: Arc<Hub>,
    pub repl: Cadence,
    /// How many minutes ahead events are announced.
    pub before: Vec<i64>,
    pub app: Option<AppSide>,
}

/// Everything there may be something to say about: what is overdue, and the
/// events still to come.
fn alerts(db: &Db, now: NaiveDateTime) -> Result<Vec<Alert>> {
    let mut all = overdue(db, now)?;
    all.extend(upcoming(db, now)?);
    Ok(all.iter().map(Alert::new).collect())
}

impl Scheduler {
    pub fn spawn(self) -> Result<()> {
        thread::Builder::new()
            .name("alerts".into())
            .spawn(move || {
                loop {
                    let mut seen = self.db.data_version().ok();
                    if let Err(e) = self.tick(clock::now()) {
                        log!("alert check failed: {e:#}");
                    }
                    let next = Instant::now() + until_next_minute();
                    while let Some(left) = next.checked_duration_since(Instant::now()) {
                        thread::sleep(left.min(CHANGE_CHECK));
                        // Something was changed, by whoever: the apps, the
                        // chat or the calendar.
                        let version = self.db.data_version().ok();
                        if version != seen {
                            seen = version;
                            if let Err(e) = self.clear(clock::now()) {
                                log!("clearing notifications failed: {e:#}");
                            }
                        }
                    }
                }
            })?;
        Ok(())
    }

    /// Between ticks: has devices remove what no longer needs doing, without
    /// making them wait for the next minute.
    fn clear(&self, now: NaiveDateTime) -> Result<()> {
        let Some(app) = &self.app else {
            return Ok(());
        };
        let alerts = alerts(&self.db, now)?;
        for d in self.db.devices()? {
            app.clear_device(&self.db, &d, &alerts, now)?;
        }
        Ok(())
    }

    pub fn tick(&self, now: NaiveDateTime) -> Result<()> {
        // A repeating task still open when its next occurrence arrives moves
        // on to that one; the old occurrence counts as missed.
        for (task, old) in self.db.roll_missed(now)? {
            log!(
                "#{} {}: missed {old}, now due {}",
                task.id,
                task.title,
                task.due_at.as_deref().unwrap_or("?")
            );
        }
        let alerts = alerts(&self.db, now)?;
        for a in &alerts {
            let say = if a.is_early() {
                early_point(a, &self.before, None) == Some(a.minutes)
            } else {
                self.repl.is_push(a.minutes)
            };
            if say {
                self.hub.publish(a);
            }
        }
        if let Some(app) = &self.app {
            for d in self.db.devices()? {
                if let Err(e) = app.tick_device(&self.db, &d, &alerts, now) {
                    log!("notifying \"{}\" failed: {e:#}", d.name);
                }
            }
        }
        Ok(())
    }
}

/// A nag waiting for an offline phone is worth showing until the next one.
const KEEP_NAG: Duration = Duration::from_secs(3 * 3600);
const KEEP_SUMMARY: Duration = Duration::from_secs(SUMMARY_LATE_HOURS as u64 * 3600);

/// How often to look for changes between ticks.
const CHANGE_CHECK: Duration = Duration::from_secs(1);

impl AppSide {
    /// Asks a device to remove notifications of tasks that were finished,
    /// moved or deleted, or that were swiped away on another device. A failure
    /// is only logged: it is tried again the next minute, and must not hold up
    /// the alerts.
    fn clear_device(
        &self,
        db: &Db,
        d: &Device,
        alerts: &[Alert],
        now: NaiveDateTime,
    ) -> Result<()> {
        let ch = d.channel();
        for l in db.active_alerts(&ch)? {
            let current = |a: &Alert| (a.task_id, &a.due_at) == (l.task_id, &l.due_at);
            if !alerts.iter().any(current) {
                db.resolve_alert(l.task_id, &l.due_at, &ch)?;
            }
        }
        let Some(to) = &d.push else {
            return Ok(());
        };
        let since = now - chrono::Duration::from_std(KEEP_CLEAR)?;
        for tasks in db.clears_owed(&ch, since)?.chunks(MAX_CLEARS) {
            match self.push.clear(d, to, tasks) {
                Ok(Sent::Ok) => {}
                Ok(Sent::Gone) => return forget(db, d, to),
                Err(e) => {
                    log!("clearing on \"{}\" failed: {e:#}", d.name);
                    return Ok(());
                }
            }
            for (id, due_at) in tasks {
                db.clear_sent(*id, due_at, &ch)?;
            }
            log!("app: asked \"{}\" to clear {}", d.name, tasks.len());
        }
        Ok(())
    }

    fn tick_device(&self, db: &Db, d: &Device, alerts: &[Alert], now: NaiveDateTime) -> Result<()> {
        self.clear_device(db, d, alerts, now)?;
        let ch = d.channel();
        let Some(to) = &d.push else {
            return Ok(()); // notifications are off, or not set up yet
        };
        let mut owed = Vec::new();
        for a in alerts {
            let log = db.sent_alert(a.task_id, &a.due_at, &ch)?;
            if let Some(point) = self.times.owed(a, log.as_ref(), now) {
                owed.push((a, point));
            }
        }
        let overdue = alerts.iter().filter(|a| !a.is_early()).count();
        for &(a, point) in &owed {
            let mut note = alert_note(a, overdue);
            for (what, early) in [("Also due", false), ("Also coming up", true)] {
                let others = owed
                    .iter()
                    .map(|(o, _)| *o)
                    .filter(|o| o.task_id != a.task_id && o.is_early() == early);
                note.body += &also(what, &others.map(|o| o.title.as_str()).collect::<Vec<_>>());
            }
            if self.push.send(d, to, &note)? == Sent::Gone {
                return forget(db, d, to);
            }
            db.record_push(a.task_id, &a.due_at, &ch, &a.title, point, a.minutes)?;
            log!("app: alert for #{} sent to \"{}\"", a.task_id, d.name);
        }
        let mut gone = false;
        self.times.summaries(db, &ch, now, |id, summary| {
            let sent = self.push.send(d, to, &summary_note(id, summary, overdue))?;
            gone |= sent == Sent::Gone;
            Ok(())
        })?;
        if gone { forget(db, d, to) } else { Ok(()) }
    }
}

/// The app was removed, or its address changed; it sends the new one itself.
fn forget(db: &Db, d: &Device, to: &PushAddress) -> Result<()> {
    log!("app: \"{}\" no longer takes notifications", d.name);
    db.clear_push_address(&to.token)
}

/// An alert as a notification. The apps give each category its buttons.
fn alert_note(a: &Alert, overdue: usize) -> Note {
    let due = a.due_at.get(11..).unwrap_or_default();
    let late = match a.minutes {
        ..0 => String::new(), // the message says when
        0 => "\ndue now".to_string(),
        m => format!("\ndue {due}, {} late", ago(m)),
    };
    Note {
        title: a.title.clone(),
        body: format!("{}{late}", a.message),
        badge: overdue,
        category: Some(if a.repeats { "REPEATING_TASK" } else { "TASK" }),
        icon: Some(a.category),
        task: Some((a.task_id, a.due_at.clone())),
        id: format!("task-{}-{}", a.task_id, compact_due(&a.due_at)),
        keep: KEEP_NAG,
    }
}

/// The tasks announced along with one. Several notifications at once are easy to
/// miss: a device stacks them, and Apple keeps only one for a device that's off.
fn also(what: &str, titles: &[&str]) -> String {
    const SHOWN: usize = 3;
    if titles.is_empty() {
        return String::new();
    }
    let more = match titles.len().saturating_sub(SHOWN) {
        0 => String::new(),
        n => format!(", +{n}"),
    };
    let shown = &titles[..titles.len().min(SHOWN)];
    format!("\n{what}: {}{more}", shown.join(", "))
}

fn summary_note(id: &str, summary: Summary, overdue: usize) -> Note {
    Note {
        title: summary.title,
        body: summary.body,
        badge: overdue,
        category: None,
        icon: None,
        task: None,
        id: id.into(),
        keep: KEEP_SUMMARY,
    }
}

/// "202612141300": the due time in a notification's id, so each occurrence
/// has its own.
fn compact_due(due_at: &str) -> String {
    due_at.chars().filter(char::is_ascii_digit).collect()
}

/// Sleep so the next check lands just after the minute turns over, which is
/// when tasks become due ("exactly at the due time").
fn until_next_minute() -> Duration {
    let now = clock::now();
    let into_minute = Duration::from_secs(now.second() as u64)
        + Duration::from_nanos(now.nanosecond() as u64 % 1_000_000_000);
    Duration::from_secs(60).saturating_sub(into_minute) + Duration::from_millis(200)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::fake::FakePush;
    use thunderhead::timeparse;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, timeparse::FORMAT).unwrap()
    }

    fn weekly(db: &Db, title: &str, due: &str) -> thunderhead::db::Task {
        let mut t = db.add(title, Some(due), None).unwrap();
        t.repeat =
            Some("FREQ=WEEKLY;INTERVAL=1;BYDAY=WE;BYHOUR=18;BYMINUTE=0;DTSTART=2026-12-16".into());
        db.save(&t).unwrap()
    }

    #[test]
    fn repl_hub_gets_every_minute() {
        let (s, _) = app_scheduler("", "");
        let rx = s.hub.subscribe();
        s.db.add("Walk Jax", Some("2026-12-14 09:00"), None)
            .unwrap();
        s.tick(at("2026-12-14 09:00")).unwrap();
        s.tick(at("2026-12-14 09:01")).unwrap();
        assert_eq!(rx.try_iter().count(), 2);
    }

    /// A scheduler with a phone ("aa") and a watch ("bb").
    fn app_scheduler(quiet: &str, summary: &str) -> (Scheduler, Arc<FakePush>) {
        let push = Arc::new(FakePush::default());
        let config: crate::config::Config =
            toml::from_str(thunderhead::config::DEFAULT_CONFIG).unwrap();
        let mut schedule = config.alerts.app;
        schedule.quiet_hours = quiet.into();
        schedule.summary_at = summary.into();
        if summary.is_empty() {
            schedule.week_summary_at = "".into();
        }
        let s = Scheduler {
            db: Db::open(":memory:").unwrap(),
            hub: Arc::new(Hub::default()),
            repl: config.alerts.repl,
            before: config.alerts.events.before.clone(),
            app: Some(AppSide {
                push: push.clone(),
                times: Times::new(&schedule, &config.alerts.events.before).unwrap(),
            }),
        };
        for (name, kind, token) in [("Phone", "phone", "aa"), ("Watch", "watch", "bb")] {
            let d = s.db.add_device(name, kind, token, None).unwrap();
            s.db.set_push_address(d.id, &address(token)).unwrap();
        }
        // Hasn't allowed notifications.
        s.db.add_device("iPad", "phone", "cc", None).unwrap();
        (s, push)
    }

    fn address(token: &str) -> PushAddress {
        PushAddress {
            token: token.into(),
            env: "production".into(),
            relay: "https://push.example.com".into(),
            key: "k".into(),
        }
    }

    /// Who got something, in order.
    fn to(push: &FakePush) -> Vec<String> {
        push.take().into_iter().map(|(to, _)| to).collect()
    }

    #[test]
    fn apps_are_pushed_on_the_cadence() {
        let (s, push) = app_scheduler("", "");
        s.db.add("Walk Jax", Some("2026-12-14 09:00"), None)
            .unwrap();
        weekly(&s.db, "Trash", "2026-12-14 08:55");
        let mut sent = Vec::new();
        for m in 0..=60 {
            let now = at("2026-12-14 09:00") + chrono::Duration::minutes(m);
            s.tick(now).unwrap();
            let notes = push.take();
            assert!(notes.iter().all(|(_, n)| n.badge == 2));
            let phone = notes.iter().filter(|(to, _)| to == "aa");
            sent.extend(
                phone
                    .filter(|(_, n)| n.title == "Walk Jax")
                    .map(|(_, n)| (m, n.clone())),
            );
            let watch = notes.iter().filter(|(to, _)| to == "bb").count();
            assert_eq!(watch * 2, notes.len(), "the watch gets the same");
        }
        let minutes: Vec<i64> = sent.iter().map(|(m, _)| *m).collect();
        assert_eq!(minutes, [0, 10, 30, 60]);
        let (first, last) = (&sent[0].1, &sent[3].1);
        assert_eq!(first.id, last.id, "each replaces the one before");
        assert_eq!(first.category, Some("TASK"));
        assert_eq!(first.task, Some((1, "2026-12-14 09:00".into())));
        let news = "\ndue now\nAlso due: Trash";
        assert!(first.body.ends_with(news), "{}", first.body);
        assert!(
            last.body.ends_with("\ndue 09:00, 1h 0m late"),
            "{}",
            last.body
        );
    }

    #[test]
    fn tasks_due_together_name_each_other() {
        let (s, push) = app_scheduler("", "");
        for title in ["Gift card", "Send a gift"] {
            s.db.add(title, Some("2026-12-14 13:00"), None).unwrap();
        }
        s.tick(at("2026-12-14 13:00")).unwrap();
        let bodies: Vec<String> = push.take().into_iter().map(|(_, n)| n.body).collect();
        assert!(bodies[0].ends_with("\nAlso due: Send a gift"), "{bodies:?}");
        assert!(bodies[1].ends_with("\nAlso due: Gift card"), "{bodies:?}");
        assert_eq!(
            also("Also due", &["a", "b", "c", "d", "e"]),
            "\nAlso due: a, b, c, +2"
        );
    }

    /// Well after today: an event isn't announced for a time before it was
    /// added.
    fn dinner(s: &Scheduler) -> i64 {
        let mut t = s.db.add("Dinner", Some("2099-12-16 19:00"), None).unwrap();
        t.category = thunderhead::category::Category::Events;
        s.db.save(&t).unwrap().id
    }

    #[test]
    fn events_are_announced_then_nag() {
        let (s, push) = app_scheduler("22:00-08:00", "");
        let repl = s.hub.subscribe();
        dinner(&s);
        s.db.add("Trash", Some("2099-12-16 19:00"), None).unwrap();
        let start = at("2099-12-16 19:00");
        let mut sent = Vec::new();
        for m in (-1450..=60).filter(|m| m % 10 == 0) {
            s.tick(start + chrono::Duration::minutes(m)).unwrap();
            let notes = push.take().into_iter();
            sent.extend(
                notes
                    .filter(|(to, n)| to == "aa" && n.title == "Dinner")
                    .map(|(_, n)| (m, n)),
            );
        }
        let minutes: Vec<i64> = sent.iter().map(|(m, _)| *m).collect();
        assert_eq!(minutes, [-1440, -60, 0, 10, 30, 60]);
        let (first, second) = (&sent[0].1, &sent[1].1);
        assert_eq!(first.body, "Coming up tomorrow at 19:00");
        assert_eq!(second.body, "Coming up in 1 hour, at 19:00");
        assert_eq!((first.badge, sent[2].1.badge), (0, 2), "not overdue yet");
        assert!(
            sent.iter().all(|(_, n)| n.id == first.id),
            "each replaces the last"
        );
        assert_eq!(first.category, Some("TASK"), "Done works early too");
        assert_eq!(first.icon, Some(thunderhead::category::Category::Events));
        assert_eq!(repl.try_iter().filter(|a| a.is_early()).count(), 2);
    }

    #[test]
    fn finishing_an_event_early_or_moving_it_stops_the_rest() {
        let (s, push) = app_scheduler("", "");
        let id = dinner(&s);
        s.tick(at("2099-12-15 19:00")).unwrap();
        assert_eq!(push.take().len(), 2);
        assert_eq!(s.db.active_alerts("app:1").unwrap().len(), 1, "still shown");
        let mut t = s.db.get(id).unwrap();
        t.due_at = Some("2099-12-18 19:00".into());
        s.db.save(&t).unwrap();
        s.tick(at("2099-12-15 19:01")).unwrap();
        assert!(s.db.active_alerts("app:1").unwrap().is_empty());
        // Down since then: one, not two.
        s.tick(at("2099-12-18 18:20")).unwrap();
        let sent = push.take();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].1.body, "Coming up in 40 min, at 19:00");

        s.db.finish(id, thunderhead::db::Outcome::Done, at("2099-12-18 18:30"))
            .unwrap();
        s.tick(at("2099-12-18 19:00")).unwrap();
        assert!(push.take().is_empty());
    }

    #[test]
    fn finishing_a_repeating_event_early_moves_it_on() {
        let (s, push) = app_scheduler("", "");
        let mut t = weekly(&s.db, "Class", "2099-12-16 18:00");
        t.category = thunderhead::category::Category::Events;
        s.db.save(&t).unwrap();
        s.tick(at("2099-12-16 17:00")).unwrap();
        assert_eq!(push.take().len(), 2);
        let now = at("2099-12-16 17:05");
        s.db.finish(t.id, thunderhead::db::Outcome::Done, now)
            .unwrap();
        let next = s.db.get(t.id).unwrap().due_at.unwrap();
        assert_eq!(next, "2099-12-23 18:00");
        s.tick(at("2099-12-16 18:00")).unwrap();
        assert!(push.take().is_empty());
    }

    #[test]
    fn repeating_tasks_can_be_skipped_from_a_notification() {
        let (s, push) = app_scheduler("", "");
        let t = weekly(&s.db, "Trash", "2026-12-16 18:00");
        s.tick(at("2026-12-16 18:00")).unwrap();
        let first = push.take()[0].1.clone();
        assert_eq!(first.category, Some("REPEATING_TASK"));
        // Done elsewhere: silence, until the next occurrence, which is its own.
        s.db.finish(t.id, thunderhead::db::Outcome::Done, at("2026-12-16 18:05"))
            .unwrap();
        s.tick(at("2026-12-16 18:10")).unwrap();
        assert!(push.take().is_empty());
        assert!(s.db.active_alerts("app:1").unwrap().is_empty());
        s.tick(at("2026-12-23 18:00")).unwrap();
        assert_ne!(push.take()[0].1.id, first.id);
    }

    #[test]
    fn apps_have_quiet_hours_and_a_summary() {
        let (s, push) = app_scheduler("22:00-08:00", "07:30");
        s.db.add("Take pills", Some("2026-12-14 23:00"), None)
            .unwrap();
        for t in ["2026-12-14 23:00", "2026-12-15 02:00", "2026-12-15 07:29"] {
            s.tick(at(t)).unwrap();
        }
        assert!(push.take().is_empty());
        s.tick(at("2026-12-15 07:30")).unwrap();
        let sent = push.take();
        assert_eq!(sent.len(), 2);
        let n = &sent[0].1;
        assert_eq!(
            (n.title.as_str(), n.badge, n.category),
            ("☀️ Tuesday: 1 overdue", 1, None)
        );
        assert!(n.body.contains("Take pills"), "{}", n.body);
        s.tick(at("2026-12-15 07:31")).unwrap();
        assert!(push.take().is_empty(), "once a day");
        s.tick(at("2026-12-15 08:00")).unwrap();
        assert_eq!(to(&push), ["aa", "bb"], "one catch-up each");
    }

    #[test]
    fn restart_catches_up_with_one_notification() {
        let (s, push) = app_scheduler("", "");
        s.db.add("Walk Jax", Some("2026-12-14 09:00"), None)
            .unwrap();
        s.db.add("Call mom", Some("2026-12-13 09:00"), None)
            .unwrap();
        // First check happens long after both were due: one each, per device.
        s.tick(at("2026-12-14 11:37")).unwrap();
        assert_eq!(push.take().len(), 4);
        s.tick(at("2026-12-14 11:38")).unwrap();
        assert!(push.take().is_empty());
    }

    #[test]
    fn a_late_summary_is_sent_only_while_it_is_useful() {
        let (s, push) = app_scheduler("", "07:30");
        s.tick(at("2026-12-14 07:29")).unwrap();
        assert!(push.take().is_empty());
        // todod was down until 9: late, but sent.
        s.tick(at("2026-12-15 09:00")).unwrap();
        assert_eq!(to(&push), ["aa", "bb"]);
        // The day after, down until the afternoon: skipped.
        s.tick(at("2026-12-16 15:00")).unwrap();
        assert!(push.take().is_empty());
    }

    #[test]
    fn the_week_is_summed_up_on_sunday_evening() {
        let (s, push) = app_scheduler("", "07:30");
        s.db.add("Dentist", Some("2026-12-22 14:00"), None).unwrap();
        s.tick(at("2026-12-19 18:00")).unwrap();
        s.tick(at("2026-12-20 17:59")).unwrap();
        assert!(push.take().is_empty(), "not on Saturday, nor early");
        s.tick(at("2026-12-20 18:00")).unwrap();
        s.tick(at("2026-12-20 18:01")).unwrap();
        let sent = push.take();
        assert_eq!(sent.len(), 2, "once for each device");
        let n = &sent[0].1;
        assert_eq!(
            (n.id.as_str(), n.title.as_str()),
            ("week", "🗓️ Next week: 1 to do")
        );
        assert_eq!(n.body, "🔔 Other: Tue Dentist");
        // Down until too late.
        s.tick(at("2026-12-27 22:01")).unwrap();
        assert!(push.take().iter().all(|(_, n)| n.id != "week"));
    }

    #[test]
    fn an_ignored_occurrence_gives_way_to_the_next() {
        let (s, push) = app_scheduler("", "");
        let t = weekly(&s.db, "Trash", "2026-12-16 18:00");
        s.tick(at("2026-12-16 18:00")).unwrap();
        push.take();
        s.tick(at("2026-12-23 18:00")).unwrap();
        let sent = push.take();
        assert_eq!(sent.len(), 2, "one per device, for the new one only");
        assert_eq!(sent[0].1.task, Some((t.id, "2026-12-23 18:00".into())));
        assert_eq!(s.db.active_alerts("app:1").unwrap().len(), 1);
    }

    #[test]
    fn a_failed_push_is_tried_again_and_holds_up_nobody() {
        let (s, push) = app_scheduler("", "");
        s.db.add("Walk Jax", Some("2026-12-14 09:00"), None)
            .unwrap();
        push.down.lock().unwrap().push("aa".into());
        s.tick(at("2026-12-14 09:00")).unwrap();
        assert_eq!(to(&push), ["bb"]);
        push.down.lock().unwrap().clear();
        s.tick(at("2026-12-14 09:01")).unwrap();
        assert_eq!(to(&push), ["aa"]);
    }

    /// Both devices were told that #1 is due, at a time near the real one:
    /// the log is stamped with that.
    fn both_told() -> (Scheduler, Arc<FakePush>, NaiveDateTime, String) {
        let (s, push) = app_scheduler("", "");
        let due = clock::now().format(timeparse::FORMAT).to_string();
        let now = at(&due);
        s.db.add("Walk Jax", Some(&due), None).unwrap();
        s.tick(now).unwrap();
        assert_eq!(to(&push), ["aa", "bb"]);
        (s, push, now, due)
    }

    #[test]
    fn finishing_clears_the_other_device() {
        let (s, push, now, due) = both_told();
        s.clear(now).unwrap();
        assert!(push.take_cleared().is_empty(), "nothing has changed");
        // Done on the watch, which clears its own.
        s.db.finish(1, thunderhead::db::Outcome::Done, now).unwrap();
        s.db.settle_alert(1, &due, "app:2").unwrap();
        s.clear(now).unwrap();
        assert_eq!(push.take_cleared(), [("aa".to_string(), vec![1])]);
        s.tick(now + chrono::Duration::minutes(1)).unwrap();
        assert!(push.take_cleared().is_empty(), "once");
    }

    #[test]
    fn a_swipe_clears_the_other_device_and_the_next_push_still_comes() {
        let (s, push, now, due) = both_told();
        s.db.dismiss_alert(1, &due, "app:1").unwrap();
        s.clear(now).unwrap();
        assert_eq!(push.take_cleared(), [("bb".to_string(), vec![1])]);
        s.tick(now + chrono::Duration::minutes(10)).unwrap();
        assert_eq!(to(&push), ["aa", "bb"]);
        assert!(push.take_cleared().is_empty());
    }

    #[test]
    fn several_clears_are_one_push_and_a_failed_one_is_tried_again() {
        let (s, push, now, due) = both_told();
        s.db.add("Call mom", Some(&due), None).unwrap();
        s.tick(now).unwrap();
        push.take();
        for id in [1, 2] {
            s.db.delete(id).unwrap();
        }
        push.down.lock().unwrap().push("aa".into());
        s.clear(now).unwrap();
        assert_eq!(push.take_cleared(), [("bb".to_string(), vec![1, 2])]);
        push.down.lock().unwrap().clear();
        s.tick(now + chrono::Duration::minutes(1)).unwrap();
        assert_eq!(push.take_cleared(), [("aa".to_string(), vec![1, 2])]);
    }

    #[test]
    fn a_device_without_the_app_is_forgotten_until_it_returns() {
        let (s, push) = app_scheduler("", "");
        s.db.add("Walk Jax", Some("2026-12-14 09:00"), None)
            .unwrap();
        push.gone.lock().unwrap().push("aa".into());
        s.tick(at("2026-12-14 09:00")).unwrap();
        assert_eq!(to(&push), ["bb"]);
        assert_eq!(s.db.devices().unwrap()[0].push, None);
        assert!(s.db.devices().unwrap()[1].push.is_some());
        // Reinstalled: a new address, and it's told at once.
        s.db.set_push_address(1, &address("dd")).unwrap();
        s.tick(at("2026-12-14 09:01")).unwrap();
        assert_eq!(to(&push), ["dd"]);
    }
}
