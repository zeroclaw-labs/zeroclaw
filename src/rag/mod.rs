// Re-export DocumentRag as the primary RAG pipeline.
// HardwareRag is retained for backward compatibility but deprecated.
pub use zeroclaw_memory::document_rag::DocumentRag;
#[allow(deprecated)]
pub use zeroclaw_memory::rag::{DatasheetChunk, HardwareRag, PinAliases};
