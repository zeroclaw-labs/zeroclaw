//! SimpleX transport configuration. Contact authorization remains owned by
//! peer_groups; this block creates only transport and call activation policy.
use serde::{Deserialize, Serialize};
use zeroclaw_macros::Configurable;

#[derive(Debug, Clone, Default, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "channels.simplex"]
#[serde(default)]
pub struct SimplexConfig {
    /// Activate this adapter. Connections are denied unless peer_groups explicitly allow them.
    pub enabled: bool,
    /// Local official SimpleX CLI endpoint. Only plaintext WebSockets bound to
    /// an exact loopback host are accepted because the CLI API is unauthenticated.
    pub websocket_url: String,
    /// External bridge executable followed by its arguments. No shell is invoked.
    pub bridge_command: Vec<String>,
    /// Accept encrypted audio calls from explicitly authorized contacts. Default: false.
    pub calls_enabled: bool,
    /// Supersede an earlier turn when this contact sends a new message.
    pub interrupt_on_new_message: bool,
}

impl SimplexConfig {
    pub fn validate(&self, alias: &str) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if !url::Url::parse(&self.websocket_url).is_ok_and(|url| {
            url.scheme() == "ws"
                && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
                && url.username().is_empty()
                && url.password().is_none()
        }) {
            crate::validation_bail!(
                ValidationFailed,
                format!("channels.simplex.{alias}.websocket_url"),
                "Set a plain WebSocket URL on localhost, 127.0.0.1 or [::1] without credentials"
            );
        }
        if self
            .bridge_command
            .first()
            .is_some_and(|s| s.trim().is_empty())
        {
            crate::validation_bail!(
                ValidationFailed,
                format!("channels.simplex.{alias}.bridge_command"),
                "Set the SimpleX bridge executable and its arguments"
            );
        }
        Ok(())
    }
}

impl crate::traits::ChannelConfig for SimplexConfig {
    fn name() -> &'static str {
        "SimpleX"
    }
    fn desc() -> &'static str {
        "Private messaging and encrypted audio calls"
    }
}

/// Live call audio and credentials must stay on the local host.
pub fn live_transcription_url_allowed(uri: &str) -> bool {
    url::Url::parse(uri).is_ok_and(|url| {
        matches!(url.scheme(), "ws" | "wss")
            && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transport_is_closed_by_default_and_refuses_remote_unauthenticated_apis() {
        let mut config = SimplexConfig::default();
        assert!(!config.enabled);
        assert!(!config.calls_enabled);
        config.enabled = true;
        config.bridge_command = vec!["bridge".into()];
        for url in [
            // Deliberately non-loopback inputs prove validation runs before connecting.
            "ws://example.org:5225", // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            "ws://0.0.0.0:5225", // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            "ws://127.0.0.2:5225", // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
            "wss://127.0.0.1:5225",
            "ws://user@localhost:5225", // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket
        ] {
            config.websocket_url = url.into();
            assert!(config.validate("test").is_err());
        }
        for url in ["ws://127.0.0.1:5225", "ws://[::1]:5225"] {
            config.websocket_url = url.into();
            assert!(config.validate("test").is_ok());
        }
    }

    #[test]
    fn call_recognition_remains_local_even_when_shared_asr_accepts_wss() {
        assert!(crate::schema::live_transcription_url_allowed(
            "wss://example.org/stream"
        ));
        assert!(!live_transcription_url_allowed("wss://example.org/stream"));
        assert!(!live_transcription_url_allowed("ws://0.0.0.0/stream"));
        assert!(live_transcription_url_allowed("ws://127.0.0.1/stream"));
        assert!(live_transcription_url_allowed("wss://[::1]/stream"));
    }
}
