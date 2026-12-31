//! A grocery list written by hand, as items; and where in the store each kind
//! of item was found, so that it need only be looked up once.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::db::{Db, timestamp};

/// A part of the store, for items without an aisle number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Department {
    Produce,
    Deli,
    Bakery,
    Meat,
    Dairy,
    Frozen,
}

impl Department {
    pub const ALL: [Department; 6] = [
        Department::Produce,
        Department::Deli,
        Department::Bakery,
        Department::Meat,
        Department::Dairy,
        Department::Frozen,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Department::Produce => "produce",
            Department::Deli => "deli",
            Department::Bakery => "bakery",
            Department::Meat => "meat",
            Department::Dairy => "dairy",
            Department::Frozen => "frozen",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Department::Produce => "Produce",
            Department::Deli => "Deli",
            Department::Bakery => "Bakery",
            Department::Meat => "Meat & seafood",
            Department::Dairy => "Dairy",
            Department::Frozen => "Frozen",
        }
    }

    /// The department a heading or a store's sign names, as in "Veggies",
    /// "MEAT" or "Meat & Seafood".
    pub fn named(text: &str) -> Option<Self> {
        plain(text).split(' ').find_map(|word| match word {
            "produce" | "fruit" | "fruits" | "vegetables" | "veggies" | "veg" => {
                Some(Department::Produce)
            }
            "deli" => Some(Department::Deli),
            "bakery" | "bread" | "breads" => Some(Department::Bakery),
            "meat" | "meats" | "seafood" | "fish" | "butcher" => Some(Department::Meat),
            "dairy" => Some(Department::Dairy),
            "frozen" | "freezer" => Some(Department::Frozen),
            _ => None,
        })
    }
}

/// One thing to buy, as written.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub text: String,
    /// Checked off in the note.
    pub done: bool,
    /// From the heading it was under.
    pub department: Option<Department>,
    /// Another store, if it was under that store's name.
    pub store: Option<String>,
}

/// A note, read.
#[derive(Debug, Default, PartialEq)]
pub struct Note {
    pub items: Vec<Item>,
    /// The lines under "Meals": what the shopping is for, not things to buy.
    pub meals: Vec<String>,
}

#[derive(Clone)]
enum Heading {
    Department(Department),
    Store(String),
    Meals,
    /// "Misc": says nothing about where.
    Other,
}

/// Reads a note's text. `other_stores` are names that head a list of things to
/// buy elsewhere.
pub fn read(text: &str, other_stores: &[String]) -> Note {
    let mut note = Note::default();
    let mut under = Heading::Other;
    let mut first = true;
    // Whether a line stands apart from the one above it, as headings do.
    let mut apart = true;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            apart = true;
            continue;
        }
        let (bulleted, done, words) = unmark(line);
        if words.is_empty() {
            continue;
        }
        // The note's own title comes with its text.
        if std::mem::take(&mut first) && !bulleted && is_title(words) {
            continue;
        }
        if !bulleted && let Some(h) = heading(words, apart, other_stores) {
            under = h;
            apart = true;
            continue;
        }
        apart = false;
        let words = words.to_string();
        let (department, store) = match &under {
            Heading::Meals => {
                note.meals.push(words);
                continue;
            }
            Heading::Department(d) => (Some(*d), None),
            Heading::Store(s) => (None, Some(s.clone())),
            Heading::Other => (None, None),
        };
        note.items.push(Item {
            text: words,
            done,
            department,
            store,
        });
    }
    note
}

/// Takes off a bullet or checkbox: whether there was one, whether it was
/// checked, and the rest.
fn unmark(line: &str) -> (bool, bool, &str) {
    const BULLETS: [&str; 7] = ["- ", "* ", "• ", "◦ ", "– ", "⁃ ", "\u{fffc}"];
    const BOXES: [(&str, bool); 9] = [
        ("[ ]", false),
        ("[]", false),
        ("[x]", true),
        ("[X]", true),
        ("☐", false),
        ("○", false),
        ("☑", true),
        ("☒", true),
        ("✓", true),
    ];
    let mut rest = line;
    let mut bulleted = false;
    if let Some(r) = BULLETS.iter().find_map(|b| rest.strip_prefix(b)) {
        (rest, bulleted) = (r.trim_start(), true);
    } else if matches!(rest, "-" | "*" | "•" | "◦") {
        return (true, false, "");
    }
    for (mark, done) in BOXES {
        if let Some(r) = rest.strip_prefix(mark) {
            return (true, done, r.trim());
        }
    }
    (bulleted, false, rest.trim())
}

fn is_title(words: &str) -> bool {
    let p = plain(words);
    p.starts_with("groc") || p.starts_with("shopping")
}

/// `apart` settles words that could be either: "Bread" with nothing above it is
/// a heading, but straight after "Eggs" it is something to buy.
fn heading(words: &str, apart: bool, other_stores: &[String]) -> Option<Heading> {
    let bare = words.trim_end_matches(':').trim();
    let p = plain(bare);
    if let Some(store) = other_stores.iter().find(|s| plain(s) == p) {
        return Some(Heading::Store(store.clone()));
    }
    let known = match p.as_str() {
        "meals" | "meal plan" | "menu" | "dinners" => Some(Heading::Meals),
        "misc" | "miscellaneous" | "other" | "pantry" | "general" | "king soopers" => {
            Some(Heading::Other)
        }
        // Not "frozen peas" or "deli ham".
        _ if only_departments(&p) => Department::named(&p).map(Heading::Department),
        _ => None,
    }?;
    let could_be_an_item = matches!(p.as_str(), "bread" | "fruit" | "fish" | "veggies" | "meat");
    (apart || !could_be_an_item || words.ends_with(':')).then_some(known)
}

fn only_departments(plain: &str) -> bool {
    plain
        .split(' ')
        .all(|w| matches!(w, "and" | "section" | "foods") || Department::named(w).is_some())
}

/// Lowercase words with single spaces, and nothing else.
pub fn plain(text: &str) -> String {
    let spaced: String = text
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '\'' | '’'))
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Where something is in the store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    Aisle(u32),
    Department(Department),
    /// A sign that is neither, as the store words it.
    Sign(String),
}

/// What is known about an item, by how it is written in notes.
#[derive(Debug, Clone, PartialEq)]
pub struct Known {
    /// What to search the store for: "spinach dip" for "Spin dip".
    pub search: String,
    /// The model's idea of the department, in case the store doesn't say.
    pub guess: Option<Department>,
}

/// What a store answered to a search, so that it needn't be asked again.
#[derive(Debug, Clone, PartialEq)]
pub struct Lookup {
    /// `None` if it had nothing, or didn't say where.
    pub place: Option<Place>,
    /// The product that was found there.
    pub product: Option<String>,
    pub looked_up: String,
}

/// A store, as it calls itself.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Shop {
    pub id: String,
    pub name: String,
    /// On one line.
    pub address: String,
    #[serde(skip)]
    pub looked_up: String,
}

pub(crate) fn create_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS groceries (
            item      TEXT PRIMARY KEY, -- as written, in plain lowercase words
            search    TEXT NOT NULL,
            guess     TEXT,             -- a department
            place     TEXT,             -- unused: see corrections
            store     TEXT,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS corrections (
            item      TEXT NOT NULL,    -- as in groceries
            store     TEXT NOT NULL,
            place     TEXT NOT NULL,    -- a Place, as text (see encode)
            updated_at TEXT NOT NULL,
            PRIMARY KEY (item, store)
        );
        CREATE TABLE IF NOT EXISTS lookups (
            search    TEXT NOT NULL,    -- the words searched for
            store     TEXT NOT NULL,
            place     TEXT,             -- NULL if nothing was found
            product   TEXT,
            looked_up TEXT NOT NULL,
            PRIMARY KEY (search, store)
        );
        CREATE TABLE IF NOT EXISTS stores (
            id        TEXT PRIMARY KEY,
            name      TEXT NOT NULL,
            address   TEXT NOT NULL,
            looked_up TEXT NOT NULL
        );",
    )?;
    move_corrections(conn)
}

/// Databases from before there was a choice of store have one correction for
/// each item, beside its meaning. Taken from there, so that one taken back
/// later doesn't return.
fn move_corrections(conn: &Connection) -> Result<()> {
    let any = conn
        .prepare("SELECT 1 FROM groceries WHERE place IS NOT NULL")?
        .exists([])?;
    if any {
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             INSERT OR IGNORE INTO corrections (item, store, place, updated_at)
                SELECT item, store, place, updated_at FROM groceries
                WHERE place IS NOT NULL AND store IS NOT NULL;
             UPDATE groceries SET place = NULL, store = NULL WHERE place IS NOT NULL;
             COMMIT;",
        )?;
    }
    Ok(())
}

fn encode(place: &Place) -> String {
    match place {
        Place::Aisle(n) => format!("aisle:{n}"),
        Place::Department(d) => format!("department:{}", d.key()),
        Place::Sign(s) => format!("sign:{s}"),
    }
}

fn decode(text: &str) -> Option<Place> {
    let (kind, value) = text.split_once(':')?;
    match kind {
        "aisle" => value.parse().ok().map(Place::Aisle),
        "department" => Department::named(value).map(Place::Department),
        "sign" => Some(Place::Sign(value.into())),
        _ => None,
    }
}

impl Db {
    pub fn grocery(&self, item: &str) -> Result<Option<Known>> {
        Ok(self
            .conn
            .query_row(
                "SELECT search, guess FROM groceries WHERE item = ?1",
                [plain(item)],
                |r| {
                    let guess: Option<String> = r.get(1)?;
                    Ok(Known {
                        search: r.get(0)?,
                        guess: guess.as_deref().and_then(Department::named),
                    })
                },
            )
            .optional()?)
    }

    pub fn save_grocery(&self, item: &str, k: &Known) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO groceries
                (item, search, guess, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                plain(item),
                k.search,
                k.guess.map(Department::key),
                timestamp()
            ],
        )?;
        Ok(())
    }

    pub fn forget_grocery(&self, item: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM groceries WHERE item = ?1", [plain(item)])?;
        Ok(())
    }

    /// Where someone said an item is in `store`.
    pub fn correction(&self, item: &str, store: &str) -> Result<Option<Place>> {
        let place: Option<String> = self
            .conn
            .query_row(
                "SELECT place FROM corrections WHERE item = ?1 AND store = ?2",
                [&plain(item), store],
                |r| r.get(0),
            )
            .optional()?;
        Ok(place.as_deref().and_then(decode))
    }

    pub fn save_correction(&self, item: &str, store: &str, place: &Place) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO corrections (item, store, place, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![plain(item), store, encode(place), timestamp()],
        )?;
        Ok(())
    }

    pub fn forget_correction(&self, item: &str, store: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM corrections WHERE item = ?1 AND store = ?2",
            [&plain(item), store],
        )?;
        Ok(())
    }

    /// What `store` last answered to a search for these words.
    pub fn lookup(&self, search: &str, store: &str) -> Result<Option<Lookup>> {
        Ok(self
            .conn
            .query_row(
                "SELECT place, product, looked_up FROM lookups WHERE search = ?1 AND store = ?2",
                [&plain(search), store],
                |r| {
                    let place: Option<String> = r.get(0)?;
                    Ok(Lookup {
                        place: place.as_deref().and_then(decode),
                        product: r.get(1)?,
                        looked_up: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn save_lookup(&self, search: &str, store: &str, l: &Lookup) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO lookups (search, store, place, product, looked_up)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                plain(search),
                store,
                l.place.as_ref().map(encode),
                l.product,
                l.looked_up
            ],
        )?;
        Ok(())
    }

    pub fn shop(&self, id: &str) -> Result<Option<Shop>> {
        Ok(self
            .conn
            .query_row(
                "SELECT name, address, looked_up FROM stores WHERE id = ?1",
                [id],
                |r| {
                    Ok(Shop {
                        id: id.into(),
                        name: r.get(0)?,
                        address: r.get(1)?,
                        looked_up: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn save_shop(&self, s: &Shop) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO stores (id, name, address, looked_up)
             VALUES (?1, ?2, ?3, ?4)",
            params![s.id, s.name, s.address, s.looked_up],
        )?;
        Ok(())
    }

    pub fn forget_lookup(&self, search: &str, store: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM lookups WHERE search = ?1 AND store = ?2",
            [&plain(search), store],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stores() -> Vec<String> {
        vec!["Target".into(), "Costco".into()]
    }

    fn texts(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.text.as_str()).collect()
    }

    /// Laid out like the real one.
    const NOTE: &str = "Groceries\nTarget\nBubble bath\n\n\nProduce\n\n\nMisc\nRanch packet\n\
        Dessert? Cookie dough?\n\nDairy\nSour cream\n\nMeat\n\n\nBread\n\n\nFrozen\nPeas\n\n\
        Meals\nmon: pot pie \nTue: pasta\n";

    #[test]
    fn a_note_with_headings() {
        let n = read(NOTE, &stores());
        assert_eq!(
            texts(&n.items),
            [
                "Bubble bath",
                "Ranch packet",
                "Dessert? Cookie dough?",
                "Sour cream",
                "Peas"
            ]
        );
        assert_eq!(n.items[0].store.as_deref(), Some("Target"));
        assert_eq!(n.items[1].store, None, "Target's list ended");
        assert_eq!(n.items[1].department, None);
        assert_eq!(n.items[3].department, Some(Department::Dairy));
        assert_eq!(n.items[4].department, Some(Department::Frozen));
        assert_eq!(n.meals, ["mon: pot pie", "Tue: pasta"]);
    }

    #[test]
    fn a_plain_list() {
        let n = read("milk\neggs\nbread\nfrozen peas\ndeli ham", &stores());
        assert_eq!(
            texts(&n.items),
            ["milk", "eggs", "bread", "frozen peas", "deli ham"]
        );
        assert!(n.items.iter().all(|i| i.department.is_none()));
        assert_eq!(read("  \n\n", &stores()), Note::default());
    }

    #[test]
    fn checkboxes_and_bullets() {
        let n = read(
            "Dairy:\n- [ ] Milk\n- [x] Eggs\n• Bread\n☑ Butter\n-\n- [ ]\nMeat & Seafood\n* Cod",
            &stores(),
        );
        assert_eq!(texts(&n.items), ["Milk", "Eggs", "Bread", "Butter", "Cod"]);
        let done: Vec<bool> = n.items.iter().map(|i| i.done).collect();
        assert_eq!(done, [false, true, false, true, false]);
        assert_eq!(n.items[2].department, Some(Department::Dairy), "an item");
        assert_eq!(n.items[4].department, Some(Department::Meat));
    }

    #[test]
    fn what_is_known_is_kept() {
        let db = Db::open(":memory:").unwrap();
        assert_eq!(db.grocery("Spin dip").unwrap(), None);
        let k = Known {
            search: "spinach dip".into(),
            guess: Some(Department::Deli),
        };
        db.save_grocery("Spin dip", &k).unwrap();
        assert_eq!(db.grocery(" spin  DIP!").unwrap(), Some(k));
        for place in [
            Place::Aisle(12),
            Place::Department(Department::Deli),
            Place::Sign("Floral: front".into()),
        ] {
            db.save_correction("Spin dip", "1", &place).unwrap();
            assert_eq!(db.correction(" spin  DIP!", "1").unwrap(), Some(place));
        }
    }

    #[test]
    fn each_store_has_its_own_corrections() {
        let db = Db::open(":memory:").unwrap();
        db.save_correction("Milk", "1", &Place::Aisle(3)).unwrap();
        db.save_correction("Milk", "2", &Place::Aisle(9)).unwrap();
        assert_eq!(db.correction("milk", "1").unwrap(), Some(Place::Aisle(3)));
        db.forget_correction("milk", "1").unwrap();
        assert_eq!(db.correction("milk", "1").unwrap(), None);
        assert_eq!(db.correction("milk", "2").unwrap(), Some(Place::Aisle(9)));
    }

    #[test]
    fn corrections_from_before_the_choice_of_store_are_moved_once() {
        let db = Db::open(":memory:").unwrap();
        db.conn
            .execute_batch(
                "INSERT INTO groceries VALUES
                    ('milk', 'whole milk', 'dairy', 'aisle:3', '1', '2026-12-29 12:00'),
                    ('limes', 'limes', NULL, NULL, NULL, '2026-12-29 12:00');",
            )
            .unwrap();
        create_tables(&db.conn).unwrap();
        assert_eq!(db.correction("milk", "1").unwrap(), Some(Place::Aisle(3)));
        assert_eq!(db.correction("limes", "1").unwrap(), None);
        assert_eq!(db.grocery("milk").unwrap().unwrap().search, "whole milk");
        db.forget_correction("milk", "1").unwrap();
        create_tables(&db.conn).unwrap();
        assert_eq!(db.correction("milk", "1").unwrap(), None, "it's gone");
    }

    #[test]
    fn a_lookup_is_kept_for_its_words_and_store() {
        let db = Db::open(":memory:").unwrap();
        let found = Lookup {
            place: Some(Place::Aisle(9)),
            product: Some("Ruffles".into()),
            looked_up: "2026-12-29 12:00".into(),
        };
        db.save_lookup("potato chips", "1", &found).unwrap();
        assert_eq!(db.lookup("Potato  Chips", "1").unwrap(), Some(found));
        assert_eq!(db.lookup("potato chips", "2").unwrap(), None);
        db.forget_lookup("potato chips", "1").unwrap();
        assert_eq!(db.lookup("potato chips", "1").unwrap(), None);
    }
}
