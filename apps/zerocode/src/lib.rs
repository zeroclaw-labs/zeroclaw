//! Reusable ZeroCode keymap contract.
//!
//! The TUI implementation belongs to the binary target. The library exists so
//! workspace tooling can derive documentation from the same keymap catalogue.

// Same rule as the binary root: no unchecked string slices.
#![cfg_attr(not(test), deny(clippy::string_slice))]

pub mod keymap;
