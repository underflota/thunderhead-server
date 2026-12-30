//! Loading `todo.toml`, the one config file shared by every interface.
//!
//! Each interface deserializes its *own* view of the file (only the sections
//! it cares about; serde ignores the rest), so adding an interface never
//! means touching another one's config type.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// The defaults, compiled in so the programs work with no file present.
pub const DEFAULT_CONFIG: &str = include_str!("../../../todo.toml");
const DEFAULT_FILE: &str = "todo.toml";

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    pub path: String,
}

/// The machine-local overrides for a config file: `todo.toml` →
/// `todo.local.toml` beside it (`./todo.local.toml` for the built-in
/// defaults). Not committed; `todod tune` writes the [llm] choice here.
pub fn local_path(source: &str) -> PathBuf {
    let base = if source == BUILT_IN {
        Path::new(DEFAULT_FILE)
    } else {
        Path::new(source)
    };
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "todo".into());
    base.with_file_name(format!("{stem}.local.toml"))
}

const BUILT_IN: &str = "built-in defaults";

/// Loads config `T` from, in order of preference: `explicit` (must exist),
/// `./todo.toml`, or the compiled-in defaults, then applies the local
/// overrides file (see `local_path`) if there is one. Returns where it came
/// from.
/// Which file `load` reads: `explicit`, else `./todo.toml` if it exists,
/// else "built-in defaults".
pub fn source_for(explicit: Option<&str>) -> String {
    match explicit {
        Some(path) => path.to_string(),
        None if Path::new(DEFAULT_FILE).exists() => DEFAULT_FILE.to_string(),
        None => BUILT_IN.to_string(),
    }
}

pub fn load<T: DeserializeOwned>(explicit: Option<&str>) -> Result<(T, String)> {
    let (text, source) = match explicit {
        Some(path) => (
            std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?,
            path.to_string(),
        ),
        None if Path::new(DEFAULT_FILE).exists() => (
            std::fs::read_to_string(DEFAULT_FILE)?,
            DEFAULT_FILE.to_string(),
        ),
        None => (DEFAULT_CONFIG.to_string(), BUILT_IN.to_string()),
    };
    let mut table: toml::Table =
        toml::from_str(&text).with_context(|| format!("parsing config from {source}"))?;
    let local = local_path(&source);
    let mut described = source.clone();
    if local.exists() {
        let text = std::fs::read_to_string(&local)
            .with_context(|| format!("reading {}", local.display()))?;
        let overrides: toml::Table =
            toml::from_str(&text).with_context(|| format!("parsing {}", local.display()))?;
        merge(&mut table, overrides);
        described = format!("{source} + {}", local.display());
    }
    let config = toml::Value::Table(table)
        .try_into()
        .with_context(|| format!("reading config from {described}"))?;
    Ok((config, described))
}

/// Overlays `over` onto `base`: tables merge key by key, anything else
/// replaces.
pub fn merge(base: &mut toml::Table, over: toml::Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge(b, o),
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

/// Expands a leading `~/` to $HOME, so config paths like
/// "~/.config/todo-agent/api_token" work.
pub fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// Reads a secret (a token) from a file, trimming whitespace. Secrets never
/// live in todo.toml itself, which is committed and compiled in.
pub fn read_secret(path: &Path) -> Result<String> {
    let s = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let s = s.trim().to_string();
    anyhow::ensure!(!s.is_empty(), "{} is empty", path.display());
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct OnlyDb {
        database: DatabaseConfig,
    }

    #[test]
    fn local_overrides() {
        assert_eq!(local_path("todo.toml"), PathBuf::from("todo.local.toml"));
        assert_eq!(local_path(BUILT_IN), PathBuf::from("todo.local.toml"));
        assert_eq!(
            local_path("/etc/todo-agent/todo.toml"),
            PathBuf::from("/etc/todo-agent/todo.local.toml")
        );

        let dir = std::env::temp_dir().join(format!("todo-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let main = dir.join("todo.toml");
        std::fs::write(
            &main,
            "[database]\npath = \"a.db\"\n[llm]\nmodel = \"small\"\nnum_ctx = 1\n",
        )
        .unwrap();
        std::fs::write(dir.join("todo.local.toml"), "[llm]\nmodel = \"big\"\n").unwrap();

        #[derive(Deserialize)]
        struct Llm {
            model: String,
            num_ctx: u32,
        }
        #[derive(Deserialize)]
        struct C {
            database: DatabaseConfig,
            llm: Llm,
        }
        let (c, source): (C, _) = load(main.to_str()).unwrap();
        assert_eq!(
            (
                c.database.path.as_str(),
                c.llm.model.as_str(),
                c.llm.num_ctx
            ),
            ("a.db", "big", 1)
        );
        assert!(source.ends_with("todo.local.toml"), "{source}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn defaults_parse_and_unrelated_sections_are_ignored() {
        let c: OnlyDb = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert_eq!(c.database.path, "todo.db");
    }
}
