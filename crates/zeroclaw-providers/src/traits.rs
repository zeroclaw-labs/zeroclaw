pub use zeroclaw_api::model_provider::*;

/// Shared typed cause retained across a stream error and its later recovery.
#[derive(Debug, Clone)]
pub(crate) struct SharedProviderError(
    std::sync::Arc<dyn std::error::Error + Send + Sync + 'static>,
);

impl SharedProviderError {
    pub(crate) fn new(error: anyhow::Error) -> Self {
        Self(std::sync::Arc::from(
            error.reallocate_into_boxed_dyn_error_without_backtrace(),
        ))
    }

    pub(crate) fn from_boxed(source: Box<dyn std::error::Error + Send + Sync + 'static>) -> Self {
        Self(std::sync::Arc::from(source))
    }

    pub(crate) fn is_same_failure(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::fmt::Display for SharedProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for SharedProviderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// Make a terminal typed stream cause retainable by borrowed recovery hooks.
pub(crate) fn share_typed_stream_source(error: StreamError) -> StreamError {
    match error {
        StreamError::ModelProviderSource(source)
            if !source.is::<SharedProviderError>()
                && std::iter::successors(
                    Some(source.as_ref() as &(dyn std::error::Error + 'static)),
                    |cause| cause.source(),
                )
                .any(|cause| cause.is::<NonRetryableProviderError>()) =>
        {
            StreamError::ModelProviderSource(Box::new(SharedProviderError::from_boxed(source)))
        }
        other => other,
    }
}

/// Marks a provider failure as definitively non-retryable without coupling
/// shared retry policy to provider-specific error text.
#[derive(Debug)]
pub struct NonRetryableProviderError {
    message: String,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl NonRetryableProviderError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
        }
    }

    #[must_use]
    pub fn with_source(
        message: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            message: message.into(),
            source: Some(Box::new(source)),
        }
    }
}

impl std::fmt::Display for NonRetryableProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for NonRetryableProviderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[derive(Debug)]
    struct NestedCause(u8);

    impl std::fmt::Display for NestedCause {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "nested {}", self.0)
        }
    }

    impl Error for NestedCause {}

    #[derive(Debug)]
    struct ProducerContext(Box<dyn Error + Send + Sync>);

    impl std::fmt::Display for ProducerContext {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "producer context: {}", self.0)
        }
    }

    impl Error for ProducerContext {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&*self.0)
        }
    }

    fn typed_source() -> Box<dyn Error + Send + Sync> {
        Box::new(NonRetryableProviderError::with_source(
            "synthetic generic terminal",
            NestedCause(7),
        ))
    }

    #[test]
    fn generic_typed_stream_cause_helper_preserves_concrete_chain_and_display() {
        let error = StreamError::ModelProviderSource(typed_source());
        let display = error.to_string();
        let error = share_typed_stream_source(error);
        assert_eq!(error.to_string(), display);
        let StreamError::ModelProviderSource(source) = error else {
            panic!("variant changed")
        };
        assert!(source.is::<SharedProviderError>());
        let marker = source.source().unwrap();
        assert!(marker.is::<NonRetryableProviderError>());
        let nested = marker.source().unwrap();
        assert_eq!(nested.downcast_ref::<NestedCause>().unwrap().0, 7);
        assert!(nested.source().is_none());

        let error = StreamError::ModelProviderSource(Box::new(ProducerContext(typed_source())));
        let display = error.to_string();
        let error = share_typed_stream_source(error);
        assert_eq!(error.to_string(), display);
        let StreamError::ModelProviderSource(source) = error else {
            panic!("variant changed")
        };
        assert!(source.is::<SharedProviderError>());
        let context = source.source().unwrap();
        assert!(context.is::<ProducerContext>());
        let marker = context.source().unwrap();
        assert!(marker.is::<NonRetryableProviderError>());
        let nested = marker.source().unwrap();
        assert_eq!(nested.downcast_ref::<NestedCause>().unwrap().0, 7);
        assert!(nested.source().is_none());
    }

    #[test]
    fn generic_typed_stream_cause_helper_does_not_wrap_existing_carrier_again() {
        let shared = SharedProviderError::new(anyhow::Error::new(
            NonRetryableProviderError::with_source("synthetic terminal", NestedCause(7)),
        ));
        let error = share_typed_stream_source(share_typed_stream_source(
            StreamError::ModelProviderSource(Box::new(shared)),
        ));
        let StreamError::ModelProviderSource(source) = error else {
            panic!("variant changed")
        };
        assert!(source.is::<SharedProviderError>());
        assert_eq!(
            std::iter::successors(Some(source.as_ref() as &(dyn Error + 'static)), |cause| {
                (*cause).source()
            })
            .filter(|cause| cause.is::<SharedProviderError>())
            .count(),
            1
        );
        assert!(source.source().unwrap().is::<NonRetryableProviderError>());
    }

    #[test]
    fn generic_typed_stream_cause_helper_preserves_untyped_sources_and_other_variants() {
        let error =
            share_typed_stream_source(StreamError::ModelProviderSource(Box::new(NestedCause(9))));
        let StreamError::ModelProviderSource(source) = error else {
            panic!("variant changed")
        };
        assert_eq!(source.downcast_ref::<NestedCause>().unwrap().0, 9);
        assert!(
            matches!(share_typed_stream_source(StreamError::ModelProvider("plain".into())), StreamError::ModelProvider(message) if message == "plain")
        );
        assert!(
            matches!(share_typed_stream_source(StreamError::ConnectFailed("connect".into())), StreamError::ConnectFailed(message) if message == "connect")
        );
        let terminal = StreamError::Terminal(typed_source()); // SOT: test-only variant preservation fixture, not a streaming producer.
        let error = share_typed_stream_source(terminal);
        assert!(matches!(&error, StreamError::Terminal(_)));
        assert!(error.source().unwrap().is::<NonRetryableProviderError>());
    }
}
