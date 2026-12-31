//! Sorts a grocery note into the order of a walk through the store.
//!
//! Where an item is comes from, in this order: what someone said, what the
//! store's own search says (`kroger.rs`), the heading it was under in the
//! note, and the model's guess. The model also turns shorthand into words worth
//! searching for ("Spin dip" → "spinach dip"). All of it is remembered, so a
//! list like last week's takes no time. The store's answers are kept by those
//! search words, so items that mean the same share one.

use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use chrono::{Months, NaiveDateTime};
use serde::Serialize;
use serde_json::json;
use thunderhead::clock;
use thunderhead::db::Db;
use thunderhead::groceries::{Department, Item, Known, Lookup, Place, Shop, plain, read};
use thunderhead::timeparse::FORMAT;

use crate::config::{Config, GroceriesConfig};
use crate::kroger::{Kroger, Nearby};
use crate::ollama::Ollama;

/// Items the model is asked about at once: its answers are capped in length.
const BATCH: usize = 10;
/// Searches at the store at the same time.
const AT_ONCE: usize = 4;
/// More than any shopping trip; each new one costs a search.
const MAX_ITEMS: usize = 200;
/// How long the store's answers are kept, also that it had nothing.
const TRUST: Months = Months::new(6);

const PROMPT: &str = "\
You turn a handwritten grocery list into products to search for at a supermarket.
You get the whole list and the week's meals as clues, then numbered items. For each \
numbered item answer one line: NUMBER | PRODUCT | DEPARTMENT
PRODUCT: the usual name of one specific product, in 1 to 4 plain words. Write out \
shorthand and fix spelling. Drop amounts, people's names and question marks. Keep the form \
it comes in (canned, frozen, shredded), but call a packet a mix.
If an item is vague, make your best guess at what this household would buy: a common \
product that suits the meals and isn't already on the list. Never answer with a vague word \
such as other, some, snacks, stuff or dessert. If several things are named, pick the most specific.
DEPARTMENT: one of produce, deli, bakery, meat, dairy, frozen, or none for \
anything on ordinary shelves (chips, cans, spices, drinks, household).
Example:
The whole list: Coke; other soda; 2 lbs chx thighs; Something sweet? Ice cream?; Taco packet; cheese
Meals: tacos
Items:
1. other soda
2. 2 lbs chx thighs
3. Something sweet? Ice cream?
4. Taco packet
5. cheese
Answer:
1 | sprite | none
2 | chicken thighs | meat
3 | ice cream | frozen
4 | taco seasoning mix | none
5 | shredded mexican cheese | dairy
Answer with those lines only.";

/// What the model makes of an item: search words, and a department.
type Meaning = (String, Option<Department>);

pub struct Groceries {
    ollama: Arc<Ollama>,
    kroger: Option<Kroger>,
    config: GroceriesConfig,
}

/// The sorted list, for an app to show.
#[derive(Debug, Serialize)]
pub struct List {
    /// Whose aisles these are, if known.
    pub store: Option<Shop>,
    pub groups: Vec<Group>,
    pub meals: Vec<String>,
    /// Why some places are missing, if something went wrong.
    pub problem: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub title: String,
    /// Things to buy in another store.
    pub elsewhere: bool,
    pub items: Vec<Entry>,
}

#[derive(Debug, Serialize)]
pub struct Entry {
    pub text: String,
    pub done: bool,
    /// What it was taken to mean, if that isn't what it says.
    pub meaning: Option<String>,
    /// The product whose place was used, to show up a wrong match.
    pub product: Option<String>,
}

/// Groups sort by this.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Spot {
    /// A step in the walk, and the aisle number.
    Walk(usize, u32),
    Sign(String),
    Unknown,
    Elsewhere(String),
}

#[derive(Debug)]
pub struct TooManyItems;

impl std::fmt::Display for TooManyItems {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "That list has more than {MAX_ITEMS} items.")
    }
}

impl std::error::Error for TooManyItems {}

impl Groceries {
    pub fn new(config: &GroceriesConfig, ollama: Arc<Ollama>) -> Result<Self> {
        config.check()?;
        Ok(Self {
            ollama,
            kroger: Kroger::new(config)?,
            config: config.clone(),
        })
    }

    /// Whether aisles can be looked up.
    pub fn has_aisles(&self) -> bool {
        self.kroger.is_some() && !self.config.store.is_empty()
    }

    /// Stores to choose from around a point. `None` if there is no choice here.
    pub fn stores_near(&self, latitude: f64, longitude: f64) -> Option<Result<Vec<Nearby>>> {
        let kroger = self.kroger.as_ref()?;
        Some(kroger.stores_near(latitude, longitude))
    }

    pub fn has_stores(&self) -> bool {
        self.kroger.is_some()
    }

    /// Sorts a note for `store`, or for the one in the settings.
    pub fn sort(&self, db: &Db, text: &str, store: Option<&str>) -> Result<List> {
        let at = store.unwrap_or(&self.config.store);
        let note = read(text, &self.config.other_stores);
        if note.items.len() > MAX_ITEMS {
            return Err(TooManyItems.into());
        }
        let here: Vec<&Item> = note.items.iter().filter(|i| i.store.is_none()).collect();
        let mut problem = None;
        let known = self.understand(db, &here, &note.meals, &mut problem)?;
        let mut said = Vec::new();
        for item in &here {
            said.push(db.correction(&item.text, at)?);
        }
        let mut unreached = None;
        let searches: Vec<&str> = known
            .iter()
            .zip(&said)
            .filter(|(_, said)| said.is_none())
            .map(|(k, _)| k.search.as_str())
            .collect();
        let lookups = self.look_up(db, at, &searches, &mut unreached)?;
        let store = self.shop(db, at, unreached.is_none())?;
        let problem = unreached.or(problem);

        let mut known = known.into_iter().zip(said);
        let mut placed: Vec<(Spot, String, Entry)> = Vec::new();
        for item in &note.items {
            let (spot, title, meaning, product) = match &item.store {
                Some(s) => (Spot::Elsewhere(s.clone()), s.clone(), None, None),
                None => {
                    let (k, said) = known.next().expect("one for each item");
                    let (place, product) = match (said, lookups.get(&k.search)) {
                        (Some(place), _) => (Some(place), None),
                        (None, Some(l)) => (l.place.clone(), l.product.clone()),
                        (None, None) => (None, None),
                    };
                    let (spot, title) = self.spot(item, k.guess, place);
                    let meaning = (k.search != plain(&item.text)).then_some(k.search);
                    (spot, title, meaning, product)
                }
            };
            let entry = Entry {
                text: item.text.clone(),
                done: item.done,
                meaning,
                product,
            };
            placed.push((spot, title, entry));
        }
        // Stable: the note's order within a group. By title too, or parts left
        // out of `order` would be mixed up.
        placed.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        let mut groups: Vec<Group> = Vec::new();
        for (spot, title, entry) in placed {
            match groups.last_mut() {
                Some(g) if g.title == title => g.items.push(entry),
                _ => groups.push(Group {
                    title,
                    elsewhere: matches!(spot, Spot::Elsewhere(_)),
                    items: vec![entry],
                }),
            }
        }
        Ok(List {
            store,
            groups,
            meals: note.meals,
            problem,
        })
    }

    fn spot(&self, item: &Item, guess: Option<Department>, place: Option<Place>) -> (Spot, String) {
        let place = place.or(item.department.or(guess).map(Place::Department));
        match place {
            Some(Place::Aisle(n)) => (
                Spot::Walk(self.config.step("aisles"), n),
                format!("Aisle {n}"),
            ),
            Some(Place::Department(d)) => {
                (Spot::Walk(self.config.step(d.key()), 0), d.title().into())
            }
            Some(Place::Sign(s)) => (Spot::Sign(s.clone()), s),
            None => (Spot::Unknown, "Not sure where".into()),
        }
    }

    /// What each item means: remembered, or from the model.
    fn understand(
        &self,
        db: &Db,
        items: &[&Item],
        meals: &[String],
        problem: &mut Option<String>,
    ) -> Result<Vec<Known>> {
        let all: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
        let clues = format!(
            "The whole list: {}\nMeals: {}",
            clipped(&all.join("; ")),
            clipped(&meals.join("; "))
        );
        let mut known = Vec::new();
        for item in items {
            known.push(db.grocery(&item.text)?);
        }
        let new: Vec<usize> = (0..items.len()).filter(|i| known[*i].is_none()).collect();
        for batch in new.chunks(BATCH) {
            let texts: Vec<&str> = batch.iter().map(|i| items[*i].text.as_str()).collect();
            let answers = match self.ask(&clues, &texts) {
                Ok(a) => a,
                Err(e) => {
                    log!("groceries: {e:#}");
                    *problem =
                        Some("The model couldn't be reached, so some places may be wrong.".into());
                    break;
                }
            };
            for (i, answer) in batch.iter().zip(answers) {
                let Some((search, guess)) = answer else {
                    continue;
                };
                let k = blank(search, guess);
                db.save_grocery(&items[*i].text, &k)?;
                known[*i] = Some(k);
            }
        }
        Ok(known
            .into_iter()
            .zip(items)
            .map(|(k, item)| k.unwrap_or_else(|| blank(searchable(&item.text), None)))
            .collect())
    }

    /// The model's search words and department for each text, where it gave any.
    fn ask(&self, clues: &str, texts: &[&str]) -> Result<Vec<Option<Meaning>>> {
        let list: Vec<String> = texts
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{}. {t}", i + 1))
            .collect();
        let reply = self.ollama.chat(
            &[
                json!({"role": "system", "content": PROMPT}),
                json!({"role": "user", "content": format!("{clues}\nItems:\n{}", list.join("\n"))}),
            ],
            &[],
        )?;
        Ok(answers(&reply.content, texts.len()))
    }

    /// The store's answers, by search words: kept ones, and for what is new or
    /// too old, fresh ones.
    fn look_up(
        &self,
        db: &Db,
        store: &str,
        searches: &[&str],
        problem: &mut Option<String>,
    ) -> Result<HashMap<String, Lookup>> {
        let mut lookups = HashMap::new();
        let Some(kroger) = self.kroger.as_ref().filter(|_| !store.is_empty()) else {
            return Ok(lookups);
        };
        let now = clock::now();
        let mut due: Vec<&str> = Vec::new();
        for search in searches.iter().copied() {
            if search.len() < 3 || lookups.contains_key(search) || due.contains(&search) {
                continue;
            }
            let kept = db.lookup(search, store)?;
            if kept.as_ref().is_none_or(|l| is_old(&l.looked_up, now)) {
                due.push(search);
            }
            // An old one still beats none, if the store can't be reached.
            if let Some(l) = kept {
                lookups.insert(search.to_string(), l);
            }
        }
        for batch in due.chunks(AT_ONCE) {
            let found: Vec<_> = std::thread::scope(|s| {
                let searches: Vec<_> = batch
                    .iter()
                    .map(|words| s.spawn(move || kroger.find(words, store)))
                    .collect();
                searches
                    .into_iter()
                    .map(|t| {
                        t.join()
                            .unwrap_or_else(|_| Err(anyhow!("a search crashed")))
                    })
                    .collect()
            });
            let mut reached = false;
            for (search, found) in batch.iter().zip(found) {
                let found = match found {
                    Ok(found) => found,
                    Err(e) => {
                        log!("groceries: {e:#}");
                        *problem = Some(
                            "Kroger couldn't be reached, so some aisles may be missing.".into(),
                        );
                        continue;
                    }
                };
                reached = true;
                let (place, product) = found.map(|f| (f.place, f.product)).unzip();
                let l = Lookup {
                    place,
                    product,
                    looked_up: now.format(FORMAT).to_string(),
                };
                db.save_lookup(search, store, &l)?;
                lookups.insert(search.to_string(), l);
            }
            // The list is worth having without the rest.
            if !reached {
                break;
            }
        }
        Ok(lookups)
    }

    /// The store's name and address: kept, or asked for if new or too old, and
    /// if `ask`. The list doesn't need it, so failing is no problem.
    fn shop(&self, db: &Db, id: &str, ask: bool) -> Result<Option<Shop>> {
        let Some(kroger) = self.kroger.as_ref().filter(|_| !id.is_empty()) else {
            return Ok(None);
        };
        let kept = db.shop(id)?;
        let now = clock::now();
        if !ask || kept.as_ref().is_some_and(|s| !is_old(&s.looked_up, now)) {
            return Ok(kept);
        }
        match kroger.store(id) {
            Ok((name, address)) => {
                let shop = Shop {
                    id: id.into(),
                    name,
                    address,
                    looked_up: now.format(FORMAT).to_string(),
                };
                db.save_shop(&shop)?;
                Ok(Some(shop))
            }
            Err(e) => {
                log!("groceries: {e:#}");
                Ok(kept)
            }
        }
    }

    /// Remembers where someone said an item is in `store`, or (`None`) forgets
    /// that and what the item means, so that the model and the store are both
    /// asked again. What was said of other stores stays.
    pub fn correct(
        &self,
        db: &Db,
        item: &str,
        place: Option<Place>,
        store: Option<&str>,
    ) -> Result<()> {
        let store = store.unwrap_or(&self.config.store);
        if let Some(place) = place {
            return db.save_correction(item, store, &place);
        }
        if let Some(k) = db.grocery(item)? {
            db.forget_lookup(&k.search, store)?;
        }
        // Its own words were searched for, if the model was down.
        db.forget_lookup(&searchable(item), store)?;
        db.forget_correction(item, store)?;
        db.forget_grocery(item)
    }
}

fn blank(search: String, guess: Option<Department>) -> Known {
    Known { search, guess }
}

/// Whether to ask the store again.
fn is_old(looked_up: &str, now: NaiveDateTime) -> bool {
    NaiveDateTime::parse_from_str(looked_up, FORMAT)
        .ok()
        .and_then(|at| at.checked_add_months(TRUST))
        .is_none_or(|until| now >= until)
}

/// Clues mustn't crowd the items out of the model's context.
fn clipped(text: &str) -> String {
    text.chars().take(1500).collect()
}

/// Kroger takes at most eight words.
fn searchable(text: &str) -> String {
    let plain = plain(text);
    plain.split(' ').take(8).collect::<Vec<_>>().join(" ")
}

/// Reads "2 | tortilla chips | none" lines, in whatever order they came.
fn answers(reply: &str, count: usize) -> Vec<Option<Meaning>> {
    let mut out = vec![None; count];
    for line in reply.lines() {
        let parts: Vec<&str> = line.split('|').map(str::trim).collect();
        let &[number, search, department] = parts.as_slice() else {
            continue;
        };
        let search = searchable(search);
        let number = number.trim_end_matches('.').parse::<usize>().ok();
        if let Some(slot) = number.and_then(|n| out.get_mut(n.checked_sub(1)?))
            && !search.is_empty()
        {
            *slot = Some((search, Department::named(department)));
        }
    }
    out
}

/// `todod groceries`: sorts the list on standard input.
pub fn sort_stdin(config: &Config) -> Result<()> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let ollama = Arc::new(Ollama::new(config.llm.clone()));
    let groceries = Groceries::new(&config.groceries, ollama)?;
    let list = groceries.sort(&Db::open(&config.database.path)?, &text, None)?;
    if !groceries.has_aisles() {
        eprintln!("(No aisles: [groceries] needs kroger_client_id and store.)\n");
    }
    print!("{}", in_words(&list));
    Ok(())
}

fn in_words(list: &List) -> String {
    let mut out = String::new();
    if let Some(s) = &list.store {
        out += &format!("{}\n{}\n\n", s.name, s.address);
    }
    for g in &list.groups {
        out += &g.title;
        out += "\n";
        for i in &g.items {
            out += &format!("  [{}] {}", if i.done { "x" } else { " " }, i.text);
            if let Some(m) = &i.meaning {
                out += &format!(" → {m}");
            }
            if let Some(p) = &i.product {
                out += &format!("   ({p})");
            }
            out += "\n";
        }
        out += "\n";
    }
    if !list.meals.is_empty() {
        out += &format!("Meals\n  {}\n", list.meals.join("\n  "));
    }
    if let Some(p) = &list.problem {
        out += &format!("\n{p}\n");
    }
    out
}

/// `todod stores ZIP`: finds the number for `store` in todo.toml.
pub fn print_stores(config: &Config, zip: &str) -> Result<()> {
    let kroger = Kroger::new(&config.groceries)?
        .ok_or_else(|| anyhow!("set kroger_client_id under [groceries] first"))?;
    let stores = kroger.stores(zip)?;
    if stores.is_empty() {
        println!("No Kroger stores near {zip}.");
    }
    for (id, name, address) in stores {
        println!("{id}  {name} ({address})");
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::kroger::tests::product;
    use serde_json::Value;
    use std::sync::Mutex;

    /// Stands in for both Ollama and Kroger. Returns its address and the
    /// requests it got.
    pub fn server(
        answer: impl Fn(&str, &str) -> (u16, Value) + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut r in server.incoming_requests() {
                let mut body = String::new();
                r.as_reader().read_to_string(&mut body).unwrap();
                let (status, reply) = answer(r.url(), &body);
                log.lock().unwrap().push(r.url().to_string());
                let _ = r.respond(
                    tiny_http::Response::from_string(reply.to_string()).with_status_code(status),
                );
            }
        });
        (address, seen)
    }

    pub fn groceries(address: &str, aisles: bool) -> Groceries {
        let mut c: Config = toml::from_str(thunderhead::config::DEFAULT_CONFIG).unwrap();
        c.llm.url = address.into();
        c.groceries.store = "62000001".into();
        Groceries {
            ollama: Arc::new(Ollama::new(c.llm)),
            kroger: aisles.then(|| Kroger::at(address, "id", "secret")),
            config: c.groceries,
        }
    }

    fn says(lines: &str) -> (u16, Value) {
        (200, json!({"message": {"content": lines}}))
    }

    fn outline(l: &List) -> Vec<(&str, Vec<&str>)> {
        l.groups
            .iter()
            .map(|g| {
                let items = g.items.iter().map(|i| i.text.as_str()).collect();
                (g.title.as_str(), items)
            })
            .collect()
    }

    const NOTE: &str = "Groceries\nTarget\nBubble bath\n\nMisc\nSpin dip\nMystery\nChips\n\
        Dairy\nSour cream\n\nProduce\nLimes\n\nMeals\nmon: tacos";

    fn both(url: &str, _: &str) -> (u16, Value) {
        let data = if url.contains("/oauth2/") {
            return (200, json!({"access_token": "t", "expires_in": 1800}));
        } else if url.contains("/locations/62000001") {
            let address = json!({"addressLine1": "1 Main St", "city": "Springfield"});
            return (
                200,
                json!({"data": {"name": "King Soopers", "address": address}}),
            );
        } else if url.contains("/api/chat") {
            return says(
                "1 | spinach dip | deli\n2 | mystery | none\n3 | potato chips | none\n\
                 4 | sour cream | dairy\n5 | limes | produce",
            );
        } else if url.contains("chips") {
            vec![product("Ruffles", "Aisle 9", "9")]
        } else if url.contains("sour") {
            vec![product("Daisy", "Aisle 21", "21")]
        } else {
            vec![]
        };
        (200, json!({"data": data}))
    }

    #[test]
    fn a_list_is_sorted_and_the_answers_remembered() {
        let (address, seen) = server(both);
        let (g, db) = (groceries(&address, true), Db::open(":memory:").unwrap());
        let list = g.sort(&db, NOTE, None).unwrap();
        assert_eq!(
            outline(&list),
            [
                ("Produce", vec!["Limes"]),
                ("Deli", vec!["Spin dip"]),
                ("Aisle 9", vec!["Chips"]),
                ("Aisle 21", vec!["Sour cream"]),
                ("Not sure where", vec!["Mystery"]),
                ("Target", vec!["Bubble bath"]),
            ]
        );
        assert!(list.groups[5].elsewhere && !list.groups[4].elsewhere);
        assert_eq!(list.meals, ["mon: tacos"]);
        assert_eq!(list.problem, None);
        let store = list.store.unwrap();
        assert_eq!(store.name, "King Soopers");
        assert_eq!(store.address, "1 Main St, Springfield");
        let chips = &list.groups[2].items[0];
        assert_eq!(chips.product.as_deref(), Some("Ruffles"));
        assert_eq!(chips.meaning.as_deref(), Some("potato chips"));
        assert_eq!(list.groups[0].items[0].meaning, None, "limes are limes");
        let asked = seen.lock().unwrap().clone();
        assert!(!asked.iter().any(|u| u.contains("ubble")), "{asked:?}");
        assert_eq!(
            asked.len(),
            9,
            "the model, a token, five searches, one with fewer words, and the store"
        );

        let again = g.sort(&db, NOTE, None).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 9, "nothing is asked twice");
        assert_eq!(again.store.unwrap().name, "King Soopers");
    }

    #[test]
    fn a_correction_sticks_until_taken_back() {
        let (address, _) = server(both);
        let (g, db) = (groceries(&address, true), Db::open(":memory:").unwrap());
        g.sort(&db, "Chips", None).unwrap();
        g.correct(&db, "chips", Some(Place::Aisle(3)), None)
            .unwrap();
        assert_eq!(
            g.sort(&db, "Chips", None).unwrap().groups[0].title,
            "Aisle 3"
        );
        g.correct(&db, "chips", None, None).unwrap();
        let title = |l: List| l.groups[0].title.clone();
        assert_eq!(db.grocery("Chips").unwrap(), None, "the model is asked too");
        assert_ne!(title(g.sort(&db, "Chips", None).unwrap()), "Aisle 3");
        g.correct(&db, "chips", Some(Place::Aisle(3)), None)
            .unwrap();
        let there = Some("62000002");
        let list = g.sort(&db, "Chips", there).unwrap();
        assert_ne!(title(list), "Aisle 3", "said of another store");
        g.correct(&db, "chips", Some(Place::Aisle(5)), there)
            .unwrap();
        assert_eq!(title(g.sort(&db, "Chips", there).unwrap()), "Aisle 5");
        assert_eq!(title(g.sort(&db, "Chips", None).unwrap()), "Aisle 3");
    }

    #[test]
    fn the_store_asked_for_is_the_one_searched() {
        let (address, seen) = server(both);
        let (g, db) = (groceries(&address, true), Db::open(":memory:").unwrap());
        g.sort(&db, "Chips", Some("62000002")).unwrap();
        let asked = seen.lock().unwrap().clone();
        assert!(asked.iter().any(|u| u.contains("/locations/62000002")));
        assert!(asked.iter().any(|u| u.contains("locationId=62000002")));
        assert!(!asked.iter().any(|u| u.contains("62000001")), "{asked:?}");
    }

    #[test]
    fn it_works_without_kroger_or_the_model() {
        let (address, _) = server(|_, _| (500, json!({})));
        let db = Db::open(":memory:").unwrap();
        let list = groceries(&address, true).sort(&db, NOTE, None).unwrap();
        assert_eq!(
            outline(&list)[..3],
            [
                ("Produce", vec!["Limes"]),
                ("Dairy", vec!["Sour cream"]),
                ("Not sure where", vec!["Spin dip", "Mystery", "Chips"]),
            ],
            "by the note's own headings"
        );
        assert!(list.problem.is_some());
        assert_eq!(db.grocery("Chips").unwrap(), None, "a failure isn't kept");

        let (address, _) = server(both);
        let list = groceries(&address, false).sort(&db, NOTE, None).unwrap();
        assert_eq!(outline(&list)[1], ("Deli", vec!["Spin dip"]), "guessed");
        assert_eq!(list.problem, None);
    }

    #[test]
    fn items_that_mean_the_same_share_a_search() {
        let (address, seen) = server(|url, body| {
            if url.contains("/api/chat") {
                return says("1 | potato chips | none\n2 | Potato Chips! | none");
            }
            both(url, body)
        });
        let (g, db) = (groceries(&address, true), Db::open(":memory:").unwrap());
        let searches = || {
            let seen = seen.lock().unwrap();
            seen.iter().filter(|u| u.contains("/products")).count()
        };
        let list = g.sort(&db, "Chips\nCrisps", None).unwrap();
        assert_eq!(outline(&list), [("Aisle 9", vec!["Chips", "Crisps"])]);
        assert_eq!(searches(), 1, "in one list");
        let list = g.sort(&db, "Bag of chips", None).unwrap();
        assert_eq!(outline(&list), [("Aisle 9", vec!["Bag of chips"])]);
        assert_eq!(searches(), 1, "in a later one, worded differently");
        g.correct(&db, "Chips", None, None).unwrap();
        g.sort(&db, "Chips", None).unwrap();
        assert_eq!(searches(), 2, "asked to look again");
    }

    #[test]
    fn parts_left_out_of_the_order_stay_together() {
        let (address, _) = server(both);
        let mut g = groceries(&address, false);
        g.config.order = vec!["aisles".into()];
        let db = Db::open(":memory:").unwrap();
        for (item, department) in [
            ("Ham", Department::Deli),
            ("Rolls", Department::Bakery),
            ("Salami", Department::Deli),
        ] {
            g.correct(&db, item, Some(Place::Department(department)), None)
                .unwrap();
        }
        let list = g.sort(&db, "Ham\nRolls\nSalami", None).unwrap();
        assert_eq!(
            outline(&list),
            [("Bakery", vec!["Rolls"]), ("Deli", vec!["Ham", "Salami"])]
        );
    }

    #[test]
    fn the_store_is_named_without_the_model() {
        let (address, _) = server(|url, body| match url.contains("/api/chat") {
            true => (500, json!({})),
            false => both(url, body),
        });
        let db = Db::open(":memory:").unwrap();
        let list = groceries(&address, true).sort(&db, "Chips", None).unwrap();
        assert!(list.problem.unwrap().contains("model"));
        assert_eq!(list.store.unwrap().name, "King Soopers");
    }

    #[test]
    fn answers_are_kept_for_six_months() {
        let (address, seen) = server(both);
        let (g, db) = (groceries(&address, true), Db::open(":memory:").unwrap());
        let store = g.config.store.clone();
        let kept = |months: u32, days: i64| {
            let at = clock::now() - Months::new(months) + chrono::Duration::days(days);
            Lookup {
                place: Some(Place::Aisle(2)),
                product: None,
                looked_up: at.format(FORMAT).to_string(),
            }
        };
        db.save_grocery("Chips", &blank("potato chips".into(), None))
            .unwrap();
        db.save_lookup("potato chips", &store, &kept(6, 3)).unwrap();
        assert_eq!(
            g.sort(&db, "Chips", None).unwrap().groups[0].title,
            "Aisle 2"
        );
        let asked = seen.lock().unwrap().clone();
        assert!(!asked.iter().any(|u| u.contains("/products")), "{asked:?}");

        db.save_lookup("potato chips", &store, &kept(6, -3))
            .unwrap();
        let (down, _) = server(|_, _| (500, json!({})));
        let list = groceries(&down, true).sort(&db, "Chips", None).unwrap();
        assert_eq!(list.groups[0].title, "Aisle 2", "old, but all there is");
        assert!(list.problem.is_some());
        assert_eq!(
            g.sort(&db, "Chips", None).unwrap().groups[0].title,
            "Aisle 9"
        );

        let nothing = Lookup {
            place: None,
            ..kept(1, 0)
        };
        assert!(
            !is_old(&nothing.looked_up, clock::now()),
            "nor is it asked in vain"
        );
    }

    #[test]
    fn the_models_answers_are_read_with_care() {
        let got = answers(
            "Answer:\n2 | Tortilla chips! | none\n1. | lime | produce\n9 | x | deli\n3 | | meat\nok",
            3,
        );
        assert_eq!(
            got,
            [
                Some(("lime".into(), Some(Department::Produce))),
                Some(("tortilla chips".into(), None)),
                None
            ]
        );
    }
}
