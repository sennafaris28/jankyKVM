//! Domain types and pure logic for jankykvm.
//!
//! No USB or display OS calls happen here; OS-specific crates (`jankykvm-usb`,
//! `jankykvm-display`) convert native data into these types. The only I/O is
//! reading/writing the config file.

pub mod config;
pub mod display;
pub mod edid;
pub mod icons;
pub mod placement;
pub mod profile;
pub mod sound;
pub mod usb;
