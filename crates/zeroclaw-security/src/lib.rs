//! Security and tool-approval subsystem for ZeroClaw.
//!
//! This crate provides:
//!
//! - [`security`] — OS sandboxes (Landlock, Firejail, Bubblewrap, Seatbelt,
//!   Docker), tamper-evident audit logging, inbound authentication providers
//!   (native pairing, peercred, OIDC + PKCE/device enrollment + refresh grants),
//!   the mTLS certificate ledger, principal resolution, leak/prompt-injection
//!   detection, external-content framing, ingress policy, OTP/estop, and
//!   optional WebAuthn support.
//! - [`approval`] — Interactive and non-interactive tool-approval policy and
//!   prompt management.

#![cfg_attr(not(test), deny(clippy::string_slice))]

pub mod approval;
pub mod security;
