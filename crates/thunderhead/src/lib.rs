//! thunderhead, the shared core: the task database and everything an
//! interface needs to work with it (checked edits, time parsing, the clock and
//! time zone, the overdue-alert rule and its messages, channel bookkeeping,
//! paired devices, grocery lists, config loading). Programs (todod, the REPL,
//! the calendar) depend on this crate and never on each other.

pub mod agenda;
pub mod alerts;
pub mod category;
pub mod channels;
pub mod clock;
pub mod config;
pub mod db;
pub mod devices;
pub mod edit;
pub mod groceries;
pub mod query;
pub mod recur;
pub mod timeparse;
