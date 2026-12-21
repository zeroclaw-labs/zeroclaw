/*
MIT License

Copyright (c) 2026 Tensorust LLC

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
*/
//! Throng runner counts for Rust callers that only need console summaries.
//! Adapted from throng-engine's detect.rs and rust.rs. Inputs are untrusted.
//! These observations must never decide whether a command succeeded.

#[derive(Debug, Default)]
pub struct TestCounts {
    pub passed: u32,
    pub failed: u32,
    pub ignored: u32,
    pub filtered: u32,
}

/// Accept counts on only one stream. A partial or overflowing summary is ambiguous.
pub fn parse_counts(runner: &str, stdout: &str, stderr: &str) -> Option<TestCounts> {
    match (parse_stream(runner, stdout)?, parse_stream(runner, stderr)?) {
        (Some(c), None) | (None, Some(c)) => Some(c),
        _ => None,
    }
}

fn parse_stream(runner: &str, stream: &str) -> Option<Option<TestCounts>> {
    let text = strip_ansi(stream);
    if runner == "unittest" {
        return parse_unittest(&text);
    }
    let mut counts = TestCounts::default();
    let mut found = false;
    for line in text.lines().rev().map(str::trim) {
        let body = match runner {
            "cargo test" => line.strip_prefix("test result: ").and_then(|s| {
                s.strip_prefix("ok. ")
                    .or_else(|| s.strip_prefix("FAILED. "))
            }),
            "pytest" => line
                .trim_matches('=')
                .trim()
                .rsplit_once(" in ")
                .filter(|(_, time)| time.starts_with(|c: char| c.is_ascii_digit()))
                .map(|(counts, _)| counts),
            "jest" | "vitest" => line
                .strip_prefix("Tests:")
                .or_else(|| line.strip_prefix("Tests ")),
            _ => return None,
        };
        let Some(body) = body else { continue };
        if runner == "pytest" && matches!(body, "no tests ran" | "no tests collected") {
            return Some(Some(TestCounts::default()));
        }
        let mut passed = false;
        let mut failed = false;
        for part in body.split([',', '|', ';']) {
            let mut words = part.split_whitespace();
            let (Some(number), Some(label)) = (words.next(), words.next()) else {
                continue;
            };
            let slot = match label {
                "passed" | "xpassed" => {
                    passed = true;
                    &mut counts.passed
                }
                "failed" | "error" | "errors" => {
                    failed = true;
                    &mut counts.failed
                }
                "skipped" | "ignored" | "xfailed" | "todo" | "pending" => &mut counts.ignored,
                "filtered" | "deselected" => &mut counts.filtered,
                _ => continue,
            };
            *slot = slot.checked_add(number.parse().ok()?)?;
            found = true;
        }
        // Each Cargo target writes a separate summary. Other runners report
        // the entire suite at the end of the stream.
        if runner == "cargo test" {
            if !passed || !failed {
                return None;
            }
        } else if found {
            break;
        }
    }
    Some(found.then_some(counts))
}

/// Adapted from Throng 0.6.0's engine detect::parse_unittest_counts.
/// Require one complete summary and consistent checked counts.
fn parse_unittest(text: &str) -> Option<Option<TestCounts>> {
    let mut lines = text.lines().map(str::trim);
    let mut found = None;
    while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix("Ran ") else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let total = words.next()?.parse::<u32>().ok()?;
        if !matches!(words.next(), Some("test" | "tests")) || words.next() != Some("in") {
            continue;
        }
        let verdict = lines.by_ref().find(|line| !line.is_empty())?;
        let (word, detail) = if let Some((word, detail)) = verdict.split_once(" (") {
            (word, detail.strip_suffix(')')?)
        } else {
            (verdict, "")
        };
        if !matches!(word, "OK" | "FAILED" | "NO TESTS RAN") || found.is_some() {
            return None;
        }
        let mut counts = TestCounts::default();
        let mut labels = std::collections::HashSet::new();
        for item in detail.split(',').filter(|item| !item.is_empty()) {
            let (label, value) = item.trim().split_once('=')?;
            if !labels.insert(label) {
                return None;
            }
            let count = value.parse::<u32>().ok()?;
            let slot = match label {
                "failures" | "errors" | "unexpected successes" => &mut counts.failed,
                "skipped" | "expected failures" => &mut counts.ignored,
                _ => return None,
            };
            *slot = slot.checked_add(count)?;
        }
        if (word == "OK" && counts.failed != 0)
            || (word == "FAILED" && counts.failed == 0)
            || (word == "NO TESTS RAN" && total != 0)
        {
            return None;
        }
        counts.passed = total.checked_sub(counts.failed.checked_add(counts.ignored)?)?;
        found = Some(counts);
    }
    Some(found)
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.peek() {
            Some('[') => {
                it.next();
                for d in it.by_ref() {
                    if ('@'..='~').contains(&d) {
                        break;
                    }
                }
            }
            Some(']') => {
                it.next();
                while let Some(d) = it.next() {
                    if d == '\x07' || (d == '\x1b' && it.peek() == Some(&'\\')) {
                        if d == '\x1b' {
                            it.next();
                        }
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}
