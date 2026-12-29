//! Nem Sim Coach engine: reads SimC output and turns it into ranked, noise-aware verdicts.
//! No UI and no network.
pub mod bloodmallet;
pub mod items;
pub mod json_scan;
pub mod ksl;
pub mod protocol;
pub mod raidbots_catalog;
pub mod raidbots_cdn;
pub mod rank;
pub mod runs;
pub mod simc_input;
pub mod simc_json;
pub mod simc_profile;
pub mod weekly_plan;
pub mod wow;
