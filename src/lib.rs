//! Calendars for agents: reads ICS feeds and answers with events placed in
//! time and free/busy. Every tool reads; nothing is ever written to a
//! calendar. A feed's URL and token are its credential, lent with each call
//! under Tracon and read from the environment standalone.
//!
//! Each call fetches the feed (or takes it from a cache that lives a minute),
//! expands recurring events in the window asked for, and keeps no
//! credential afterwards.

pub mod config;
pub mod contract;
pub mod expand;
pub mod fetch;
pub mod ics;
pub mod mcp;
#[cfg(unix)]
pub mod serve;
pub mod tools;
