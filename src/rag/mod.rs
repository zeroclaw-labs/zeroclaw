// Re-export DocumentRag as the primary RAG pipeline.
// HardwareRag is retained for backward compatibility but deprecated.
pub use zeroclaw_memory::document_rag::DocumentRag;
#[expect(deprecated, reason = "preserve the public HardwareRag import")]
pub use zeroclaw_memory::rag::HardwareRag;
pub use zeroclaw_memory::rag::{
    DatasheetChunk, PinAliases, infer_board_from_path, parse_pin_aliases,
};
