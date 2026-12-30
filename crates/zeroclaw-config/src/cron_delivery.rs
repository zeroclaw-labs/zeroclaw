//! Schema vocabulary for channel delivery selected by cron tools.

/// Channel names exposed by the cron tool schemas. Actual runtime delivery is
/// provided by the registered channel delivery handler, not this static enum.
pub const CRON_DELIVERY_SCHEMA_CHANNELS: &[&str] = &[
    "telegram",
    "discord",
    "slack",
    "mattermost",
    "msteams",
    "zulip",
    "matrix",
    "xmpp",
    "qq",
    "whatsapp",
    "webhook",
    "lark",
    "feishu",
    "dingtalk",
    "wechat",
    "signal",
    "email",
    "nostr",
];

/// JSON Schema `pattern` for a cron delivery channel.
///
/// Accepts either a bare channel type (`telegram`) or a configured instance's
/// composite key (`telegram.work`). The tool descriptions recommend the
/// composite form, and a bare-type enum would reject exactly what they
/// recommend — `cron_update` in particular has no other unambiguous way to
/// select one instance in a multi-instance setup.
///
/// Built from `CRON_DELIVERY_SCHEMA_CHANNELS` so the supported types stay
/// declared once.
pub fn cron_delivery_channel_pattern() -> String {
    format!(
        "^({})(\\.[A-Za-z0-9_-]+)?$",
        CRON_DELIVERY_SCHEMA_CHANNELS.join("|")
    )
}
