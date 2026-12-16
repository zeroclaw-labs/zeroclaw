use super::protected::{contains_generated_toml_block, missing_protected_literal};
use crate::util::*;
use pulldown_cmark::{Event, Parser, Tag};
use std::collections::HashMap;
use std::process::Command;

#[derive(Debug)]
struct PoEntry {
    reference: String,
    msgstr_line: usize,
    msgid: String,
    msgstr: String,
}

pub fn run(release_examples: bool) -> anyhow::Result<()> {
    let root = repo_root();
    let po_dir = po_dir(&root);
    require_tool("msgfmt", "apt install gettext / brew install gettext")?;

    if release_examples {
        for code in locales().into_iter().filter(|code| code != "en") {
            anyhow::ensure!(
                po_dir.join(format!("{code}.po")).is_file(),
                "missing release catalogue {code}.po"
            );
        }
    }

    let mut entries: Vec<_> = std::fs::read_dir(&po_dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "po"))
        .collect();
    entries.sort_by_key(|e| e.path());

    let mut failed = false;
    for entry in entries {
        let path = entry.path();
        let locale = path.file_stem().unwrap_or_default().to_string_lossy();
        let status = Command::new("msgfmt")
            .args(["--check-format", "-o", "/dev/null"])
            .arg(&path)
            .status()?;
        if !status.success() {
            eprintln!("FAIL: {locale}");
            failed = true;
        }
        let raw = std::fs::read_to_string(&path)?;
        let po_entries = parse_po_entries(&raw);
        if release_examples {
            anyhow::ensure!(
                !po_entries.is_empty(),
                "empty release catalogue {locale}.po"
            );
            for entry in &po_entries {
                if let Some(reason) = changed_example(entry) {
                    eprintln!(
                        "FAIL: {locale}.po:{}: release example ({reason}) at {}",
                        entry.msgstr_line, entry.reference
                    );
                    failed = true;
                }
            }
        }
        for (entry, reason) in audit_generated_responses(&po_entries) {
            eprintln!(
                "FAIL: {locale}:{}: generated-response translation ({reason}) at {}",
                entry.msgstr_line, entry.reference
            );
            failed = true;
        }
        for (entry, literal) in audit_protected_literals(&po_entries) {
            eprintln!(
                "FAIL: {locale}:{}: protected-literal translation ({}) missing {:?} at {}",
                entry.msgstr_line, literal.reason, literal.text, entry.reference
            );
            failed = true;
        }
        for (entry, path) in audit_local_path_leaks(&po_entries) {
            eprintln!(
                "FAIL: {locale}:{}: local-path-leak translation ({path}) at {}",
                entry.msgstr_line, entry.reference
            );
            failed = true;
        }
    }

    if failed {
        anyhow::bail!("one or more .po files failed catalogue checks");
    }
    println!("All .po files OK.");
    Ok(())
}

// gettext may split a code block into individual comments, values, and keys.
// Protect the syntax of those fragments while allowing localized prose.
fn changed_example(entry: &PoEntry) -> Option<&'static str> {
    let source = entry.msgid.as_str();
    let translated = entry.msgstr.as_str();
    if translated.is_empty() || source == translated {
        return None;
    }
    if source.contains("/config/") && config_links(source) != config_links(translated) {
        return Some("dashboard link destination");
    }
    if ["# PROVIDE:", "# REQUIRE:", "# BEFORE:", "# KEYWORD:"]
        .into_iter()
        .any(|prefix| source.starts_with(prefix))
    {
        return Some("service directive");
    }
    if source.starts_with("# ")
        && source.ends_with('\n')
        && source.lines().all(|line| line.starts_with('#'))
        && translated
            .lines()
            .any(|line| !line.trim_start().starts_with('#'))
    {
        return Some("missing command comment marker");
    }
    if duration(source)
        || source
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix(" ago\""))
            .is_some_and(duration)
    {
        return Some("duration or relative timestamp");
    }
    if let Some((code, comment)) = source.split_once(" #") {
        let code = code.trim_end();
        let translated_code = translated.split_once(" #").map(|(s, _)| s.trim_end());
        if matches!(code, "\"\"" | "''") && translated_code != Some(code) {
            return Some("empty argument before comment");
        }
        // A YAML scalar, its comment, and the next indented key can share a msgid.
        if let Some((_, key)) = comment.split_once('\n')
            && key.starts_with(' ')
            && !key.trim().is_empty()
            && key
                .trim()
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            && (translated_code != Some(code)
                || translated.split_once('\n').map(|(_, tail)| tail) != Some(key))
        {
            return Some("YAML value or indented key");
        }
    }
    None
}

fn duration(value: &str) -> bool {
    ["ms", "s", "m", "h"].into_iter().any(|unit| {
        value
            .strip_suffix(unit)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
    })
}

fn config_links(text: &str) -> Vec<String> {
    let mut links = Vec::new();
    for event in Parser::new(text) {
        if let Event::Start(Tag::Link { dest_url, .. }) = event
            && dest_url.contains("/config/")
        {
            links.push(dest_url.to_string());
        }
    }
    links.sort_unstable();
    links
}

fn audit_generated_responses(entries: &[PoEntry]) -> Vec<(&PoEntry, &'static str)> {
    entries
        .iter()
        .filter_map(|entry| generated_response_reason(entry).map(|reason| (entry, reason)))
        .collect()
}

fn audit_protected_literals(
    entries: &[PoEntry],
) -> Vec<(&PoEntry, super::protected::ProtectedLiteral)> {
    entries
        .iter()
        .filter_map(|entry| {
            missing_protected_literal(&entry.msgid, &entry.msgstr).map(|literal| (entry, literal))
        })
        .collect()
}

fn audit_local_path_leaks(entries: &[PoEntry]) -> Vec<(&PoEntry, String)> {
    entries
        .iter()
        .filter_map(|entry| {
            introduced_local_absolute_path(&entry.msgid, &entry.msgstr).map(|path| (entry, path))
        })
        .collect()
}

fn parse_po_entries(raw: &str) -> Vec<PoEntry> {
    let mut entries = Vec::new();
    let mut references = Vec::new();
    let mut msgid_lines = Vec::new();
    let mut msgstr_lines = Vec::new();
    let mut msgid_line = 0usize;
    let mut msgstr_line = 0usize;
    let mut in_msgid = false;
    let mut in_msgstr = false;

    for (idx, line) in raw.lines().enumerate() {
        let line_number = idx + 1;
        if let Some(reference) = line.strip_prefix("#: ") {
            references.push(reference.to_string());
            continue;
        }

        if let Some(rest) = line.strip_prefix("msgid ") {
            commit_po_entry(
                &mut entries,
                &references,
                msgid_line,
                msgstr_line,
                &msgid_lines,
                &msgstr_lines,
            );
            msgid_lines.clear();
            msgstr_lines.clear();
            msgstr_line = 0;
            msgid_line = line_number;
            in_msgid = true;
            in_msgstr = false;
            msgid_lines.push(rest.to_string());
            continue;
        }

        if let Some(rest) = msgstr_value(line) {
            in_msgid = false;
            in_msgstr = true;
            if msgstr_line == 0 {
                msgstr_line = line_number;
            }
            msgstr_lines.push(rest.to_string());
            continue;
        }

        if line.trim_start().starts_with('"') {
            if in_msgid {
                msgid_lines.push(line.trim().to_string());
            } else if in_msgstr {
                msgstr_lines.push(line.trim().to_string());
            }
            continue;
        }

        if line.trim().is_empty() {
            commit_po_entry(
                &mut entries,
                &references,
                msgid_line,
                msgstr_line,
                &msgid_lines,
                &msgstr_lines,
            );
            references.clear();
            msgid_lines.clear();
            msgstr_lines.clear();
            msgid_line = 0;
            msgstr_line = 0;
            in_msgid = false;
            in_msgstr = false;
        }
    }

    commit_po_entry(
        &mut entries,
        &references,
        msgid_line,
        msgstr_line,
        &msgid_lines,
        &msgstr_lines,
    );
    entries
}

fn msgstr_value(line: &str) -> Option<&str> {
    if let Some(rest) = line.strip_prefix("msgstr ") {
        return Some(rest);
    }
    let rest = line.strip_prefix("msgstr[")?;
    let (_, value) = rest.split_once("] ")?;
    Some(value)
}

fn commit_po_entry(
    entries: &mut Vec<PoEntry>,
    references: &[String],
    msgid_line: usize,
    msgstr_line: usize,
    msgid_lines: &[String],
    msgstr_lines: &[String],
) {
    if msgid_lines.is_empty() {
        return;
    }
    let msgid = decode_po_string(msgid_lines);
    if msgid.is_empty() {
        return;
    }
    entries.push(PoEntry {
        reference: references.join(" "),
        msgstr_line: msgstr_line.max(msgid_line),
        msgid,
        msgstr: decode_po_string(msgstr_lines),
    });
}

fn decode_po_string(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        let inner = line.trim();
        if !(inner.starts_with('"') && inner.ends_with('"') && inner.len() >= 2) {
            continue;
        }
        let mut chars = inner[1..inner.len() - 1].chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        }
    }
    out
}

fn generated_response_reason(entry: &PoEntry) -> Option<&'static str> {
    if entry.msgstr.trim().is_empty() {
        return None;
    }

    let source_len = entry.msgid.chars().count().max(1);
    let translation_len = entry.msgstr.chars().count();
    let ratio = translation_len as f64 / source_len as f64;

    if translation_len > (source_len * 3).max(80)
        && contains_assistant_response_phrase(&entry.msgstr)
    {
        return Some("assistant-response phrase");
    }
    if contains_generated_toml_block(&entry.msgid, &entry.msgstr) {
        return Some("generated TOML block");
    }
    if translation_len > (source_len * 4).max(300)
        && has_markdown_heading_outside_code(&entry.msgstr)
        && !has_markdown_heading_outside_code(&entry.msgid)
    {
        return Some("generated document headings");
    }
    if translation_len > (source_len * 4).max(250) && contains_generated_doc_metadata(&entry.msgstr)
    {
        return Some("generated metadata block");
    }
    if translation_len > (source_len * 3).max(250) && has_repeated_generated_sentence(&entry.msgstr)
    {
        return Some("repeated generated prose");
    }
    if source_len <= 24 && translation_len > 220 && ratio > 8.0 {
        return Some("short source expanded excessively");
    }

    None
}

#[cfg(test)]
fn protected_literal_reason(entry: &PoEntry) -> Option<&'static str> {
    missing_protected_literal(&entry.msgid, &entry.msgstr).map(|literal| literal.reason)
}

const LOCAL_POSIX_PATH_ROOTS: &[&str] = &[
    "/Users",
    "/home",
    "/private/tmp",
    "/private/var/folders",
    "/tmp",
    "/var/folders",
    "/var/tmp",
    "/Volumes",
];

pub fn introduced_local_absolute_path(source: &str, translation: &str) -> Option<String> {
    let translation_paths = local_absolute_paths(translation);
    if translation_paths.is_empty() {
        return None;
    }

    let source_paths = local_absolute_paths(source);
    translation_paths
        .into_iter()
        .find(|path| !source_paths.contains(path))
}

fn local_absolute_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for (idx, _) in text.char_indices() {
        if (starts_local_posix_path(text, idx) || starts_windows_absolute_path(text, idx))
            && let Some(path) = extract_path_at(text, idx)
        {
            paths.push(path);
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

fn starts_local_posix_path(text: &str, idx: usize) -> bool {
    path_boundary_before(text, idx)
        && LOCAL_POSIX_PATH_ROOTS.iter().any(|root| {
            text[idx..].strip_prefix(root).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with('/') || path_boundary_after_root(rest)
            })
        })
}

fn starts_windows_absolute_path(text: &str, idx: usize) -> bool {
    let bytes = text.as_bytes();
    path_boundary_before(text, idx)
        && idx + 2 < bytes.len()
        && bytes[idx].is_ascii_alphabetic()
        && bytes[idx + 1] == b':'
        && matches!(bytes[idx + 2], b'\\' | b'/')
        && !matches!(bytes.get(idx + 3), Some(b'\\' | b'/'))
}

fn path_boundary_before(text: &str, idx: usize) -> bool {
    idx == 0
        || text[..idx].chars().next_back().is_some_and(|c| {
            c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '(' | '[' | '{')
        })
}

fn path_boundary_after_root(rest: &str) -> bool {
    rest.chars().next().is_some_and(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\''
                    | '`'
                    | '<'
                    | '>'
                    | ')'
                    | ']'
                    | '}'
                    | '.'
                    | ','
                    | ';'
                    | ':'
                    | '!'
                    | '?'
                    | '。'
                    | '，'
                    | '；'
                    | '：'
                    | '！'
                    | '？'
            )
    })
}

fn extract_path_at(text: &str, start: usize) -> Option<String> {
    let mut end = text.len();
    for (offset, c) in text[start..].char_indices() {
        if offset == 0 {
            continue;
        }
        if c.is_whitespace() {
            let rest = &text[start + offset + c.len_utf8()..];
            if path_continues_after_space(rest) {
                continue;
            }
            end = start + offset;
            break;
        }
        if matches!(c, '"' | '\'' | '`' | '<' | '>' | ')' | ']' | '}') {
            end = start + offset;
            break;
        }
    }
    let path = text[start..end].trim_end_matches([
        '.', ',', ';', ':', '!', '?', '。', '，', '；', '：', '！', '？',
    ]);
    (!path.is_empty()).then(|| path.to_string())
}

fn path_continues_after_space(rest: &str) -> bool {
    let token = rest
        .trim_start()
        .split(|c: char| {
            c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | ')' | ']' | '}')
        })
        .next()
        .unwrap_or_default();
    token.contains('/') || token.contains('\\')
}

fn contains_assistant_response_phrase(text: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "please provide",
        "provide the text",
        "provide more context",
        "more context",
        "i can translate",
        "i will translate",
        "here is",
        "pourriez-vous me communiquer",
        "chaîne semble incomplète",
        "文脈",
        "提供できます",
        "翻訳を提供",
        "特定の文脈",
        "以下の手順",
        "正式に通知",
        "última actualización",
        "发布日期",
        "最后更新",
        "最後更新",
        "作者",
        "发布日",
        "バージョン",
        "ライセンス",
    ];
    let lower = text.to_lowercase();
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

fn contains_generated_doc_metadata(text: &str) -> bool {
    [
        "**Última actualización:**",
        "**Autor:**",
        "**Estado:**",
        "**版本**",
        "**发布日期**",
        "**最后更新**",
        "**最後更新**",
        "**Version:**",
        "**Status:**",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn has_markdown_heading_outside_code(text: &str) -> bool {
    let mut in_code = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        let hashes = trimmed.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && trimmed.chars().nth(hashes) == Some(' ') {
            return true;
        }
    }
    false
}

fn has_repeated_generated_sentence(text: &str) -> bool {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for sentence in text
        .split(['.', '!', '?', '。', '！', '？'])
        .map(str::trim)
        .filter(|sentence| sentence.chars().count() >= 24)
    {
        let count = seen
            .entry(sentence)
            .and_modify(|count| *count += 1)
            .or_insert(1);
        if *count >= 3 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(msgid: &str, msgstr: &str) -> PoEntry {
        PoEntry {
            reference: "src/example.md".to_string(),
            msgstr_line: 2,
            msgid: msgid.to_string(),
            msgstr: msgstr.to_string(),
        }
    }

    #[test]
    fn release_examples_keep_shell_arguments_and_comment_markers() {
        for (source, translation, reason) in [
            (
                "\"\"    # empty value removes the entry\n",
                "# valor vacío elimina la entrada\n",
                "empty argument before comment",
            ),
            ("# stop it\n", "Detener\n", "missing command comment marker"),
            ("# PROVIDE: zeroclaw\n", "zeroclaw\n", "service directive"),
            (
                "# KEYWORD: shutdown\n",
                "# MOT-CLÉ : shutdown\n",
                "service directive",
            ),
            (
                "\"1h ago\"",
                "\"hace 1 hora\"",
                "duration or relative timestamp",
            ),
        ] {
            assert_eq!(changed_example(&entry(source, translation)), Some(reason));
        }
    }

    #[test]
    fn release_examples_check_multiline_po_fragments_and_report_the_msgstr_line() {
        let raw = r#"#: src/setup/container.md
msgid ""
"Recreate   # One instance per workspace\n"
"  template"
msgstr ""
"重新创建   # 每个工作区一个实例\n"
"  模板"
"#;
        let entries = parse_po_entries(raw);
        assert_eq!(entries.len(), 1);
        let item = &entries[0];
        assert_eq!(item.msgstr_line, 5);
        assert_eq!(item.reference, "src/setup/container.md");
        for text in [
            item.msgstr.as_str(),
            "Recreate   # 翻译\n  模板",
            "重新创建   # 翻译\n  template",
            "Recreate   # 翻译\ntemplate",
        ] {
            assert_eq!(
                changed_example(&entry(&item.msgid, text)),
                Some("YAML value or indented key")
            );
        }
        for source in ["10s", "60s", "500ms"] {
            assert_eq!(
                changed_example(&entry(source, "10秒")),
                Some("duration or relative timestamp")
            );
        }
    }

    #[test]
    fn release_examples_compare_dashboard_destinations_even_when_labels_match() {
        let source = "Open [`/config/a/b`](http://127.0.0.1:42617/config/a/b)";
        for text in [
            "Ouvrir [`/config/a/b`](http://127.0.0.1:42617/config/a.b)",
            "Ouvrir [`/config/a/b`](./index.md)",
            "Ouvrir `/config/a/b`",
        ] {
            assert_eq!(
                changed_example(&entry(source, text)),
                Some("dashboard link destination")
            );
        }
    }

    #[test]
    fn release_examples_allow_localized_prose_comments_and_empty_fallback() {
        for (source, translation) in [
            ("# stop it\n", "# detener el servicio\n"),
            ("# KEYWORD: shutdown\n", ""),
            ("# Section", "Titre"),
            ("10s left", "残り10秒"),
            ("Read #12", "Lire le ticket 12"),
            ("\"\"   # remove\n", "\"\" # 削除\n"),
            (
                "Recreate   # one\n  template",
                "Recreate # 一つ\n  template",
            ),
            (
                "[A](/config/a) [B](/config/b)",
                "[B](/config/b) puis [A](/config/a)",
            ),
        ] {
            assert_eq!(changed_example(&entry(source, translation)), None);
        }
    }

    #[test]
    fn flags_generated_document_response() {
        let msgstr = format!(
            "{}{}",
            "**版本**：1.0\n**发布日期**：2023-10-01\n\n# 插件注册表治理文档\n\n## 1. 简介\n\n",
            "这是一个完整的新文档，而不是源字符串的翻译。它继续描述治理委员会、审核流程、撤销流程、透明度要求和版本历史。".repeat(12)
        );
        let issue = entry(
            "Write the Plugin Registry governance document (who controls the registry, how plugins are reviewed, how compromised plugins are revoked)",
            &msgstr,
        );
        assert_eq!(
            generated_response_reason(&issue),
            Some("assistant-response phrase")
        );
    }

    #[test]
    fn flags_assistant_request_for_more_context() {
        let issue = entry(
            "When",
            "もし特定の文脈や技術文書での使用例があれば、より正確な翻訳を提供できます。もし特定の文脈や技術文書での使用例があれば、より正確な翻訳を提供できます。もし特定の文脈や技術文書での使用例があれば、より正確な翻訳を提供できます。",
        );
        assert_eq!(
            generated_response_reason(&issue),
            Some("assistant-response phrase")
        );
    }

    #[test]
    fn flags_repeated_generated_prose() {
        let msgstr = format!(
            "{}{}",
            "このフローは、ストリーミング、ツール呼び出し、セキュリティゲートを注釈付きで示しています。".repeat(12),
            "「ユーザーがメッセージを送信」してから「エージェントが返信する」までの間の処理フローを、ストリーミング、ツール呼び出し、セキュリティゲートを注釈付きで示します。"
        );
        let issue = entry(
            "What happens between \"user sends a message\" and \"agent replies\" — the full path, with streaming, tool calls, and security gates annotated.",
            &msgstr,
        );
        assert_eq!(
            generated_response_reason(&issue),
            Some("repeated generated prose")
        );
    }

    #[test]
    fn does_not_flag_normal_translation_with_code_fence_comment() {
        let clean = entry(
            "```toml\n# Correct\nweb_dist_dir = \"/absolute/path\"\n```",
            "```toml\n# Correct\nweb_dist_dir = \"/absolute/path\"\n```",
        );
        assert_eq!(generated_response_reason(&clean), None);
    }

    #[test]
    fn flags_generated_toml_fence_in_translation() {
        let issue = entry(
            "Configure the gateway before exposing it.",
            "在公开之前配置网关。\n\n```toml\n[gateway]\nhost = \"0.0.0.0\"\nport = 42617\n```",
        );
        assert_eq!(
            generated_response_reason(&issue),
            Some("generated TOML block")
        );
    }

    #[test]
    fn flags_generated_toml_like_block_in_translation() {
        let issue = entry(
            "Set the model provider in config.",
            "[providers.models.openai.default]\napi_key = \"...\"\nmodel = \"gpt-5\"",
        );
        assert_eq!(
            generated_response_reason(&issue),
            Some("generated TOML block")
        );
    }

    #[test]
    fn allows_source_toml_blocks() {
        let clean = entry(
            "```toml\n[gateway]\nhost = \"127.0.0.1\"\nport = 42617\n```",
            "```toml\n[gateway]\nhost = \"127.0.0.1\"\nport = 42617\n```",
        );
        assert_eq!(generated_response_reason(&clean), None);
    }

    #[test]
    fn flags_translated_command_literal_for_6407() {
        let issue = entry(
            "[`zeroclaw daemon`↴](#zeroclaw-daemon)",
            "[`zeroclaw 守护进程`↴](#zeroclaw-daemon)",
        );
        assert_eq!(generated_response_reason(&issue), None);
        assert_eq!(
            protected_literal_reason(&issue),
            Some("machine-facing code literal changed")
        );
    }

    #[test]
    fn flags_translated_toml_keys_for_6407() {
        let issue = entry(
            "```toml\n[observability]\nruntime_trace_mode = \"rolling\"\nruntime_trace_path = \"state/runtime-trace.jsonl\"\n```",
            "```toml\n[可观测性]\n运行时跟踪模式 = \"rolling\"\n运行时跟踪路径 = \"state/runtime-trace.jsonl\"\n```",
        );
        assert_eq!(
            protected_literal_reason(&issue),
            Some("machine-facing code literal changed")
        );
    }

    #[test]
    fn flags_single_word_toml_keys_for_6407() {
        let issue = entry(
            "```toml\n[agent]\nenabled = true\nmodel = \"openai.default\"\n```",
            "```toml\n[agent]\n启用 = true\n模型 = \"openai.default\"\n```",
        );
        assert_eq!(
            protected_literal_reason(&issue),
            Some("machine-facing code literal changed")
        );
    }

    #[test]
    fn flags_quoted_dotted_toml_sections_for_6407() {
        let issue = entry(
            "```toml\n[cost.rates.providers.models.anthropic.\"claude.opus\"]\ninput = 15.0\n```",
            "```toml\n[cost.rates.providers.models.anthropic.\"claude-opus\"]\ninput = 15.0\n```",
        );
        assert_eq!(
            protected_literal_reason(&issue),
            Some("machine-facing code literal changed")
        );
    }

    #[test]
    fn ignores_non_toml_fenced_config_like_text() {
        let clean = entry(
            "```text\n[placeholder]\nexample_value = 1\n```",
            "```text\n[marcador]\nvalor_de_ejemplo = 1\n```",
        );
        assert_eq!(protected_literal_reason(&clean), None);
    }

    #[test]
    fn flags_translated_product_name_for_6407() {
        let issue = entry("The ZeroClaw Maturity Framework", "零爪成熟度框架");
        assert_eq!(
            protected_literal_reason(&issue),
            Some("protected product/protocol name changed")
        );
    }

    #[test]
    fn allows_translated_prose_around_preserved_literals() {
        let clean = entry(
            "Run `zeroclaw daemon` after setting `[observability]`.",
            "设置 `[observability]` 后运行 `zeroclaw daemon`。",
        );
        assert_eq!(protected_literal_reason(&clean), None);
    }

    #[test]
    fn allows_translated_cli_placeholders() {
        let clean = entry(
            "**Usage:** `zeroclaw [OPTIONS] <COMMAND>`",
            "**Uso:** `zeroclaw [OPCIONES] <COMANDO>`",
        );
        assert_eq!(protected_literal_reason(&clean), None);
    }

    #[test]
    fn flags_translation_introduced_posix_local_path() {
        let issue = entry(
            "The failure log is next to the catalog.",
            "Le journal est dans /Users/alice/zeroclaw/docs/book/po/fr.failures.log.",
        );
        let entries = vec![issue];
        let leaks = audit_local_path_leaks(&entries);
        assert_eq!(
            leaks[0].1.as_str(),
            "/Users/alice/zeroclaw/docs/book/po/fr.failures.log"
        );
    }

    #[test]
    fn flags_translation_introduced_private_tmp_and_volume_paths() {
        let private_tmp = entry(
            "The failure log is next to the catalog.",
            "日志位于 /private/tmp/zeroclaw/zh-CN.failures.log。",
        );
        assert_eq!(
            introduced_local_absolute_path(&private_tmp.msgid, &private_tmp.msgstr).as_deref(),
            Some("/private/tmp/zeroclaw/zh-CN.failures.log")
        );

        let volume = entry(
            "The failure log is next to the catalog.",
            "ログは /Volumes/Example Disk/zeroclaw/ja.failures.log にあります。",
        );
        assert_eq!(
            introduced_local_absolute_path(&volume.msgid, &volume.msgstr).as_deref(),
            Some("/Volumes/Example Disk/zeroclaw/ja.failures.log")
        );
    }

    #[test]
    fn flags_translation_introduced_windows_local_path() {
        let issue = entry(
            "The failure log is next to the catalog.",
            r#"El registro está en C:\Users\Alice\zeroclaw\docs\book\po\es.failures.log."#,
        );
        assert_eq!(
            introduced_local_absolute_path(&issue.msgid, &issue.msgstr).as_deref(),
            Some(r#"C:\Users\Alice\zeroclaw\docs\book\po\es.failures.log"#)
        );
    }

    #[test]
    fn allows_source_preserved_absolute_path() {
        let clean = entry(
            "Write `/home/alice/zeroclaw/web/dist` instead of `~/zeroclaw/web/dist`.",
            "Escriba `/home/alice/zeroclaw/web/dist` en lugar de `~/zeroclaw/web/dist`.",
        );
        assert_eq!(protected_literal_reason(&clean), None);
        assert_eq!(
            introduced_local_absolute_path(&clean.msgid, &clean.msgstr),
            None
        );
    }

    #[test]
    fn allows_urls_without_treating_them_as_local_paths() {
        let clean = entry(
            "Open https://example.com/docs for details.",
            "詳細は https://example.com/docs を開いてください。",
        );
        assert_eq!(
            introduced_local_absolute_path(&clean.msgid, &clean.msgstr),
            None
        );
    }

    #[test]
    fn allows_translation_introduced_urls() {
        let clean = entry(
            "Open the public docs site for details.",
            "詳細は https://example.com/docs を開いてください。",
        );
        assert_eq!(
            introduced_local_absolute_path(&clean.msgid, &clean.msgstr),
            None
        );
    }

    #[test]
    fn flags_translation_introduced_bare_local_temp_dirs() {
        for path in ["/tmp", "/var/tmp", "/private/tmp"] {
            let issue = entry(
                "The failure log is next to the catalog.",
                &format!("See `{path}` for the generated log."),
            );
            assert_eq!(
                introduced_local_absolute_path(&issue.msgid, &issue.msgstr).as_deref(),
                Some(path)
            );
        }
    }

    #[test]
    fn parses_plural_msgstr_variants_for_audit() {
        // This fixture intentionally contains generated-response contamination so
        // grep-based follow-up audits do not mistake it for leaked catalog content.
        let raw = r#"#: src/example.md
msgid "item"
msgid_plural "items"
msgstr[0] ""
msgstr[1] "Please provide more context so I can translate this correctly. Please provide more context so I can translate this correctly. Please provide more context so I can translate this correctly."
"#;

        let entries = parse_po_entries(raw);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].msgstr_line, 4);
        assert_eq!(
            generated_response_reason(&entries[0]),
            Some("assistant-response phrase")
        );
    }
}
