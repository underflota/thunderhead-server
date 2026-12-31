//! Kroger's public API (King Soopers is a Kroger chain): which aisle something
//! is in. Only search words and the store's number are sent.
//! https://developer.kroger.com/reference/api/product-api-public

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Serialize;
use serde_json::Value;
use thunderhead::groceries::{Department, Place};

use crate::config::GroceriesConfig;

const API: &str = "https://api.kroger.com/v1";
/// Results come by relevance: enough to outvote an odd first one.
const RESULTS: &str = "10";

pub struct Kroger {
    http: ureq::Agent,
    api: String,
    client_id: String,
    secret: String,
    /// The current access token, and when to get another.
    token: Mutex<Option<(String, Instant)>>,
}

/// How far to look for stores, in miles, and how many to show on a map.
const RADIUS: &str = "15";
const NEARBY: &str = "50";

/// A store to choose.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Nearby {
    pub id: String,
    pub name: String,
    /// On one line.
    pub address: String,
    pub latitude: f64,
    pub longitude: f64,
}

/// Where a search led.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub place: Place,
    pub product: String,
}

impl Kroger {
    /// `None` if there is no client id.
    pub fn new(config: &GroceriesConfig) -> Result<Option<Self>> {
        let client_id = config.kroger_client_id.trim();
        if client_id.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::at(API, client_id, &config.kroger_secret()?)))
    }

    pub fn at(api: &str, client_id: &str, secret: &str) -> Self {
        Self {
            http: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(5))
                .timeout_read(Duration::from_secs(10))
                .build(),
            api: api.into(),
            client_id: client_id.into(),
            secret: secret.into(),
            token: Mutex::default(),
        }
    }

    fn token(&self) -> Result<String> {
        let mut held = self.token.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((token, until)) = &*held
            && Instant::now() < *until
        {
            return Ok(token.clone());
        }
        let login = BASE64.encode(format!("{}:{}", self.client_id, self.secret));
        let reply: Value = self
            .http
            .post(&format!("{}/connect/oauth2/token", self.api))
            .set("Authorization", &format!("Basic {login}"))
            .send_form(&[
                ("grant_type", "client_credentials"),
                ("scope", "product.compact"),
            ])
            .map_err(|e| match e {
                ureq::Error::Status(code @ (400 | 401), _) => {
                    anyhow!("Kroger refused the client id or secret ({code})")
                }
                e => anyhow!("can't sign in to Kroger: {e}"),
            })?
            .into_json()
            .context("reading Kroger's token")?;
        let Some(token) = reply["access_token"].as_str() else {
            bail!("Kroger sent no access token");
        };
        let lasts = reply["expires_in"].as_u64().unwrap_or(1800);
        let until = Instant::now() + Duration::from_secs(lasts.saturating_sub(60));
        *held = Some((token.into(), until));
        Ok(token.into())
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let mut request = self
            .http
            .get(&format!("{}{path}", self.api))
            .set("Accept", "application/json")
            .set("Authorization", &format!("Bearer {}", self.token()?));
        for (name, value) in query {
            request = request.query(name, value);
        }
        match request.call() {
            Ok(r) => r.into_json().context("reading Kroger's reply"),
            Err(ureq::Error::Status(code, _)) => {
                if code == 401 {
                    *self.token.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                bail!("Kroger answered {code} to {path}")
            }
            Err(e) => bail!("can't reach Kroger: {e}"),
        }
    }

    /// Where `store` keeps what matches `words`, if it says. Every word has to
    /// match something, so if nothing does, the last one is left out.
    pub fn find(&self, words: &str, store: &str) -> Result<Option<Found>> {
        let mut words = words;
        loop {
            let reply = self.get(
                "/products",
                &[
                    ("filter.term", words),
                    ("filter.locationId", store),
                    ("filter.limit", RESULTS),
                ],
            )?;
            let nothing = reply["data"].as_array().is_none_or(|d| d.is_empty());
            match words.rsplit_once(' ') {
                Some((fewer, _)) if nothing && fewer.len() >= 3 => words = fewer,
                _ => return Ok(best(&reply)),
            }
        }
    }

    /// A store's name and address.
    pub fn store(&self, id: &str) -> Result<(String, String)> {
        let reply = self.get(&format!("/locations/{id}"), &[])?;
        let s = &reply["data"];
        let name = s["name"]
            .as_str()
            .context("Kroger doesn't name the store")?;
        Ok((name.into(), address(&s["address"])))
    }

    /// Stores near a ZIP code: number, name and address.
    pub fn stores(&self, zip: &str) -> Result<Vec<(String, String, String)>> {
        let reply = self.get(
            "/locations",
            &[("filter.zipCode.near", zip), ("filter.limit", "50")],
        )?;
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        Ok(reply["data"]
            .as_array()
            .map(|all| {
                all.iter()
                    .map(|s| {
                        let address = address(&s["address"]);
                        (text(&s["locationId"]), text(&s["name"]), address)
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Stores around a point, the nearest first.
    pub fn stores_near(&self, latitude: f64, longitude: f64) -> Result<Vec<Nearby>> {
        let reply = self.get(
            "/locations",
            &[
                ("filter.lat.near", &latitude.to_string()),
                ("filter.lon.near", &longitude.to_string()),
                ("filter.radiusInMiles", RADIUS),
                ("filter.limit", NEARBY),
            ],
        )?;
        let all = reply["data"].as_array();
        Ok(all.into_iter().flatten().filter_map(nearby).collect())
    }
}

/// `None` if it can't be put on a map, or isn't somewhere to buy groceries.
/// Kroger lists its warehouses and delivery sites too, with letters in their
/// ids ("540FC001"); a store's has only digits.
fn nearby(s: &Value) -> Option<Nearby> {
    let id = s["locationId"].as_str()?;
    if !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let name = s["name"].as_str()?;
    let lower = name.to_lowercase();
    if ["fuel", "jeweler", "pharmacy"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return None;
    }
    Some(Nearby {
        id: id.into(),
        name: name.into(),
        address: address(&s["address"]),
        latitude: s["geolocation"]["latitude"].as_f64()?,
        longitude: s["geolocation"]["longitude"].as_f64()?,
    })
}

/// "1 Main St, Springfield, IL 62701", or as much of it as there is.
fn address(a: &Value) -> String {
    let part = |name: &str| a[name].as_str().unwrap_or_default().trim().to_string();
    let state = format!("{} {}", part("state"), part("zipCode"));
    [part("addressLine1"), part("city"), state.trim().into()]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The place that fits the results best. Each votes for everywhere it is kept,
/// the more relevant the more: a search for milk may well start with a
/// chocolate bar, and one for cilantro end with five jars of it dried.
fn best(reply: &Value) -> Option<Found> {
    let results = reply["data"].as_array()?;
    let mut votes: Vec<(Found, usize)> = Vec::new();
    for (rank, result) in results.iter().enumerate() {
        let mut places: Vec<Place> = Vec::new();
        for l in result["aisleLocations"].as_array().into_iter().flatten() {
            if let Some(p) = place(l)
                && !places.contains(&p)
            {
                places.push(p);
            }
        }
        for place in places {
            // The first counts twice as much as the last, no more.
            let weight = 2 * results.len() - rank;
            match votes.iter_mut().find(|(f, _)| f.place == place) {
                Some((_, sum)) => *sum += weight,
                None => {
                    let product = result["description"].as_str().unwrap_or_default().into();
                    votes.push((Found { place, product }, weight));
                }
            }
        }
    }
    // Of equals, a numbered aisle is the easiest to find.
    let best = votes
        .into_iter()
        .rev() // max_by_key takes the last of equals
        .max_by_key(|(f, sum)| (*sum, matches!(f.place, Place::Aisle(_))))?;
    Some(best.0)
}

/// Extra displays, and the shop at the gas station: true, but not where to look.
const ASIDES: [&str; 5] = ["c-store", "fuel", "checklane", "front", "grocery"];

fn place(location: &Value) -> Option<Place> {
    let sign = location["description"].as_str().unwrap_or_default().trim();
    let lower = sign.to_lowercase();
    if ASIDES.iter().any(|a| lower.starts_with(a)) {
        return None;
    }
    let number = location["number"]
        .as_str()
        .and_then(|n| n.trim().parse().ok())
        .filter(|n| *n > 0);
    let is_aisle = sign.is_empty() || lower.starts_with("aisle");
    match (is_aisle, number) {
        (true, Some(n)) => Some(Place::Aisle(n)),
        // Departments have numbers too, but nobody hangs them up.
        _ => match Department::named(sign) {
            Some(d) => Some(Place::Department(d)),
            None => {
                // "BACK WALL" as "Back wall"
                let mut letters = lower.chars();
                let first = letters.next()?;
                Some(Place::Sign(first.to_uppercase().chain(letters).collect()))
            }
        },
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    pub fn product(name: &str, sign: &str, number: &str) -> Value {
        json!({"description": name,
               "aisleLocations": [{"description": sign, "number": number, "side": "L"}]})
    }

    #[test]
    fn signs_become_places() {
        let at = |sign: &str, number: &str| place(&json!({"description": sign, "number": number}));
        assert_eq!(at("Aisle 35", "35"), Some(Place::Aisle(35)));
        assert_eq!(at("AISLE 7", "7"), Some(Place::Aisle(7)));
        assert_eq!(at("", "7"), Some(Place::Aisle(7)));
        assert_eq!(
            at("PRODUCE", "351"),
            Some(Place::Department(Department::Produce))
        );
        assert_eq!(at("Floral", "0"), Some(Place::Sign("Floral".into())));
        assert_eq!(
            at("BAKERY 7", "461"),
            Some(Place::Department(Department::Bakery))
        );
        assert_eq!(
            at("BACK WALL", "152"),
            Some(Place::Sign("Back wall".into()))
        );
        assert_eq!(at("C-STORE 4", "804"), None);
        assert_eq!(at("FUEL CENTER", "900"), None);
        assert_eq!(at("CHECKLANE 12", "300"), None);
        assert_eq!(at("", ""), None);
    }

    #[test]
    fn an_address_is_one_line() {
        let a = json!({"addressLine1": "1 Main St", "city": "Springfield", "state": "IL",
                       "zipCode": "62701", "county": "JEFFERSON"});
        assert_eq!(address(&a), "1 Main St, Springfield, IL 62701");
        assert_eq!(address(&json!({"city": "Springfield"})), "Springfield");
    }

    #[test]
    fn only_grocery_stores_that_fit_on_a_map_are_offered() {
        let store = json!({"locationId": "62000001", "name": "Corner Market",
            "address": {"addressLine1": "1 Main St", "city": "Springfield"},
            "geolocation": {"latitude": 39.8, "longitude": -89.6, "latLng": "39.8,-89.6"}});
        let found = nearby(&store).unwrap();
        assert_eq!((found.latitude, found.longitude), (39.8, -89.6));
        assert_eq!(found.address, "1 Main St, Springfield");
        let but = |field: &str, value: Value| {
            let mut s = store.clone();
            s[field] = value;
            nearby(&s)
        };
        assert_eq!(but("name", json!("Corner Market Fuel Center")), None);
        assert_eq!(but("name", json!("Corner Market Pharmacy")), None);
        assert_eq!(but("locationId", json!("540FC001")), None);
        assert_eq!(but("geolocation", Value::Null), None);
    }

    #[test]
    fn the_place_that_fits_best_wins() {
        let reply = json!({"data": [
            product("Milk chocolate bar", "Aisle 4", "4"),
            {"description": "Oat milk"},
            {"description": "Goat milk", "aisleLocations": []},
            product("2% milk", "Aisle 22", "22"),
            product("Whole milk", "Aisle 22", "22"),
        ]});
        let found = best(&reply).unwrap();
        assert_eq!(
            (found.place, found.product.as_str()),
            (Place::Aisle(22), "2% milk")
        );
        let reply = json!({"data": [
            product("Cilantro", "PRODUCE", "105"),
            product("Dried cilantro", "AISLE 4", "4"),
        ]});
        let fresh = Place::Department(Department::Produce);
        assert_eq!(best(&reply).unwrap().place, fresh);
        let both = json!({"data": [{"description": "Tortillas", "aisleLocations": [
            {"description": "C-STORE 2", "number": "802"},
            {"description": "DAIRY", "number": "100"},
            {"description": "AISLE 4", "number": "4"},
        ]}]});
        assert_eq!(best(&both).unwrap().place, Place::Aisle(4));
        assert_eq!(best(&json!({"data": []})), None);
        assert_eq!(best(&json!({})), None);
    }
}
