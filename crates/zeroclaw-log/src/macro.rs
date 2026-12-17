//! `record!` — the sole logging surface for the workspace.

/// Emit a structured ZeroClaw log event. The single positional `Event`
/// expression carries the typed payload; the trailing literal is the
/// human-readable message.
#[macro_export]
macro_rules! record {
    ($level:ident, $event:expr, $msg:expr $(,)?) => {{
        $crate::record!(@emit $level, $event, $msg);
    }};
    ($level:ident, $event:expr, $msg:expr, tool_io = $payload:expr $(,)?) => {{
        // Keep capture in the tracing field expression: when the callsite is
        // disabled, do not build or scrub a payload that no sink will see.
        $crate::record!(@emit $level, $event, $msg,
            zc_tool_io = &$payload as &$crate::writer::ToolLogPayload as &(dyn ::std::error::Error + 'static));
    }};
    (@emit $level:ident, $event:expr, $msg:expr $(, $field:ident = $value:expr)?) => {{
        let __zc_event: $crate::Event = $event;
        $crate::__private::tracing::event!(
            target: "zeroclaw_log_event",
            $crate::__private::tracing::Level::$level,
            zc_name = %__zc_event.name,
            zc_action = %__zc_event.action.as_str(),
            zc_outcome = %__zc_event.outcome_str(),
            zc_category = %__zc_event.category_str(),
            zc_attrs = %__zc_event.attrs_str(),
            zc_ephemeral_attrs = %__zc_event.ephemeral_attrs_str(),
            zc_has_duration = %__zc_event.has_duration(),
            zc_duration_ms = %__zc_event.duration_ms_or_zero(),
            zc_file = %file!(),
            zc_line = %line!(),
            $($field = $value,)?
            message = %$msg,
        );
    }};
}

#[macro_export]
macro_rules! attribution_span {
    ($attributable:expr) => {{
        let __zc_thing = $attributable;
        let __zc_role = $crate::__private::zeroclaw_api::attribution::Attributable::role(__zc_thing);
        let __zc_alias = $crate::__private::zeroclaw_api::attribution::Attributable::alias(__zc_thing);
        $crate::__private::tracing::info_span!(
            target: "zeroclaw_log_internal_attribution",
            "zeroclaw_attribution",
            zc_role_family = %__zc_role.family_str(),
            zc_role_type = %__zc_role.composite_type().unwrap_or(""),
            zc_attribution_field = %__zc_role.attribution_field().unwrap_or(""),
            zc_composite_prefix = %__zc_role.composite_prefix().unwrap_or(""),
            zc_default_category = %__zc_role.default_category(),
            zc_alias = %__zc_alias,
        )
    }};
}

#[macro_export]
macro_rules! scope {
    ($($key:ident : $value:expr),+ $(,)? => $body:expr) => {{
        use $crate::__private::tracing::Instrument;
        ($body).instrument($crate::__private::tracing::info_span!(
            target: "zeroclaw_log_internal_scope",
            "zeroclaw_scope",
            $($key = %($value)),+
        ))
    }};
}

#[cfg(test)]
mod tests {
    use crate::{Action, Event, EventOutcome};
    use serde_json::json;

    // `record!` reaches the global subscriber, and once any test in this crate
    // installs the capture subscriber that path runs `writer::record_event`.
    // Without the writer lock these events land in whatever tempdir a
    // concurrent `writer::tests` case has installed, and that test then counts
    // a line it never wrote.
    use crate::writer::WRITER_TEST_LOCK;

    #[test]
    fn filtered_debug_does_not_prepare_tool_payload() {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .with_max_level(tracing::Level::INFO)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let calls = std::cell::Cell::new(0);
            let capture = || {
                calls.set(calls.get() + 1);
                crate::writer::ToolLogPayload::capture("example", "example", || json!({}))
            };
            record!(
                DEBUG,
                Event::new(module_path!(), Action::Invoke),
                "start",
                tool_io = capture()
            );
            assert_eq!(calls.get(), 0);
            record!(
                WARN,
                Event::new(module_path!(), Action::Fail),
                "failed",
                tool_io = capture()
            );
            assert_eq!(calls.get(), 1);
        });
    }

    #[test]
    fn record_compiles_minimal() {
        let _writer_guard = WRITER_TEST_LOCK.lock();
        record!(INFO, Event::new(module_path!(), Action::Note), "hello");
    }

    #[test]
    fn record_compiles_with_attrs_and_outcome() {
        let _writer_guard = WRITER_TEST_LOCK.lock();
        record!(
            WARN,
            Event::new(module_path!(), Action::Fail)
                .with_outcome(EventOutcome::Failure)
                .with_attrs(json!({"code": 42})),
            "failed"
        );
    }

    #[test]
    fn record_compiles_with_duration() {
        let _writer_guard = WRITER_TEST_LOCK.lock();
        record!(
            INFO,
            Event::new(module_path!(), Action::Complete)
                .with_outcome(EventOutcome::Success)
                .with_duration(123),
            "done"
        );
    }
}
