//! The ledger's domain, shared by every store and server.
//!
//! Nothing here performs IO: callers pass in events, prices and the current time, and
//! get back validated values, estimates, rollup plans and report rows. A store only
//! fetches and persists; the arithmetic that decides what a report says lives here, so
//! the SQLite and Postgres stores cannot drift apart on it.

pub mod event;
pub mod ids;
pub mod labels;
pub mod pricing;
pub mod report;
pub mod rollup;
pub mod time;
pub mod totals;
