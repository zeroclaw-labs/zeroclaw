#![cfg(feature = "agent-runtime")]

use std::path::Path;
use zeroclaw::rag::{infer_board_from_path, parse_pin_aliases};

#[test]
fn datasheet_helpers_remain_available_through_the_public_rag_module() {
    let base = Path::new("datasheets");
    let path = base.join("uno.md");
    assert_eq!(infer_board_from_path(&path, base).as_deref(), Some("uno"));
    let aliases = parse_pin_aliases("## Pin Aliases\nindicator: 13");
    assert_eq!(aliases.get("indicator"), Some(&13));
}
