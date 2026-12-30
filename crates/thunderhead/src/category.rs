//! The kinds of task there are. The model picks one from what was said; the
//! apps and the calendar can change it. Each has its own icon, and events are
//! announced ahead of time (see `alerts`).
//!
//! Stored as `key` in `tasks.category`; empty (tasks from before there were
//! types) or unknown means `Other`.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Category {
    Health,
    House,
    Work,
    Events,
    #[default]
    Other,
}

impl Category {
    /// In the order summaries list them.
    pub const ALL: [Category; 5] = [
        Category::Health,
        Category::House,
        Category::Work,
        Category::Events,
        Category::Other,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Category::Health => "health",
            Category::House => "house",
            Category::Work => "work",
            Category::Events => "events",
            Category::Other => "other",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Category::Health => "Health",
            Category::House => "House",
            Category::Work => "Work",
            Category::Events => "Events",
            Category::Other => "Other",
        }
    }

    /// The icon, where only text can be shown.
    pub fn emoji(self) -> &'static str {
        match self {
            Category::Health => "❤️",
            Category::House => "🏠",
            Category::Work => "💼",
            Category::Events => "🎉",
            Category::Other => "🔔",
        }
    }

    /// Whether someone's words name this type: "what house stuff do I have?",
    /// "that's work". The model may only act on a type that was named, so that
    /// it can't quietly change one.
    pub fn is_named_in(self, text: &str) -> bool {
        let names: &[&str] = match self {
            Category::Health => &["health", "medical", "medicine", "wellness", "fitness"],
            Category::House => &["house", "home", "chore", "household", "pet"],
            Category::Work => &["work", "job", "office"],
            Category::Events => &["event", "appointment", "meeting"],
            Category::Other => &["other", "misc", "miscellaneous", "uncategorized"],
        };
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| names.contains(&w) || w.strip_suffix('s').is_some_and(|w| names.contains(&w)))
    }

    /// `None` if there is no such type.
    pub fn parse(s: &str) -> Option<Category> {
        let s = s.trim().to_lowercase();
        // The model may drop the s.
        let s = if s == "event" { "events" } else { &s };
        Self::ALL.into_iter().find(|c| c.key() == s)
    }
}

impl Serialize for Category {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.key())
    }
}

impl<'de> Deserialize<'de> for Category {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = Option::<String>::deserialize(d)?.unwrap_or_default();
        Ok(Self::parse(&s).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_read_back() {
        for c in Category::ALL {
            assert_eq!(Category::parse(c.key()), Some(c));
            assert_eq!(Category::parse(c.name()), Some(c));
        }
        assert_eq!(Category::parse("event"), Some(Category::Events));
        assert_eq!(Category::parse("chores"), None);
        assert_eq!(Category::parse(""), None);
        for c in Category::ALL {
            assert!(c.is_named_in(c.name()) && !c.is_named_in("walk jax"));
        }
        assert!(Category::House.is_named_in("any chores today?"));
    }
}
