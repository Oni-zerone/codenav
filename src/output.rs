//! Tool output for LLMs: a compact YAML-like rendering of JSON results and a cut to an
//! approximate token budget, with the truncation notice at the top so a reader cannot
//! mistake a cut for an absence.
//!
//! The budget is soft: an output that misses it by a small margin is returned whole,
//! because repeating the call for the last few lines costs more than the cut saves.

use serde_json::{Map, Value};

pub const CHARS_PER_TOKEN: usize = 3;
pub const DEFAULT_TOKEN_BUDGET: usize = 2000;
pub const MIN_TOKEN_BUDGET: usize = 200;
pub const MAX_TOKEN_BUDGET: usize = 100_000;
/// An output up to this much over its budget is returned whole instead of being cut.
pub const SOFT_MARGIN_PERCENT: usize = 25;
/// Room kept for the truncation notice when the output has to be cut.
pub(crate) const NOTICE_RESERVE: usize = 300;
/// The names of the cut sections take at most this much of the notice.
const CUT_NAMES_MAX: usize = 100;
/// Section names longer than this are clipped in the notice.
const SECTION_NAME_MAX: usize = 40;
/// A section is cut line by line only while less than this many quarters of the room
/// are used; past that it is dropped whole, so the output does not stop mid-list.
const PARTIAL_BELOW_QUARTERS: u128 = 3;
/// The section naming every test file to run: whatever room is left, it is cut line by
/// line and never dropped whole, since each name counts by itself.
pub(crate) const ALL_TESTS: &str = "tests_by_directory";
/// Room kept for the `… N more lines cut` marker of a partially shown block.
const MARKER_RESERVE: usize = 40;
/// Headers longer than this are clipped, so they cannot eat the budget.
const HEADER_MAX: usize = 400;
/// Collections of scalars shorter than this are written on one line.
const INLINE_MAX: usize = 200;

/// Whether an output of `len` bytes is returned whole for `token_budget`: within the
/// budget plus the soft margin. The margin never takes an output past the maximum
/// budget, which stays a hard limit.
pub fn fits_whole(len: usize, token_budget: usize) -> bool {
    let hard = token_budget.saturating_mul(CHARS_PER_TOKEN);
    let margin = (hard as u128 * SOFT_MARGIN_PERCENT as u128 / 100) as usize;
    let ceiling = hard.max(MAX_TOKEN_BUDGET * CHARS_PER_TOKEN);
    len <= hard.saturating_add(margin).min(ceiling)
}

/// The notice that opens a cut output: what is shown (`shown`, then `cut` for what was
/// left out, possibly empty), and the budget that shows all `full` bytes.
fn truncation_notice(
    shown: &str,
    cut: &str,
    full: usize,
    token_budget: usize,
    hint: &str,
) -> String {
    let needed = full.div_ceil(CHARS_PER_TOKEN);
    let advice = if needed <= MAX_TOKEN_BUDGET {
        format!("token_budget={needed} would show all; or {hint}")
    } else {
        format!("the full output exceeds the max token_budget={MAX_TOKEN_BUDGET}; {hint}")
    };
    format!("[!] TRUNCATED: showing {shown} (~{token_budget}-token budget){cut}. {advice}.")
}

/// Keeps whole blocks within the budget, cutting the first block that does not fit
/// line by line, and announces any cut at the top. `unit` names what a block is
/// ("nodes", "lines"); `hint` tells the reader how to narrow the request.
///
/// An output within the soft margin over the budget is returned whole; a cut one stays
/// within the budget. Lengths are measured on the exact text written, so the suggested
/// budget in the notice is always enough to show everything.
pub fn fit_blocks(
    header: &str,
    blocks: &[Vec<String>],
    token_budget: usize,
    unit: &str,
    hint: &str,
) -> String {
    // Node blocks are separated by a blank line, plain lines are not.
    let sep = if unit == "nodes" { "\n\n" } else { "\n" };
    let limit = token_budget.saturating_mul(CHARS_PER_TOKEN);
    let header = clip(header, HEADER_MAX);
    let rendered: Vec<String> = blocks.iter().map(|b| b.join("\n")).collect();
    let all = join(&header, None, sep, &rendered);
    if fits_whole(all.len(), token_budget) {
        return all;
    }
    let full = all.len();

    // Cut: header + body must leave room for the notice.
    let budget = limit.saturating_sub(NOTICE_RESERVE);
    let prefix = if header.is_empty() {
        0
    } else {
        header.len() + sep.len()
    };
    let mut body = String::new();
    let mut whole = 0;
    let mut partial = false;
    for (b, text) in blocks.iter().zip(&rendered) {
        let gap = if body.is_empty() { 0 } else { sep.len() };
        if prefix + body.len() + gap + text.len() <= budget {
            body.push_str(&sep[..gap]);
            body.push_str(text);
            whole += 1;
            continue;
        }
        // The first block that does not fit is cut line by line, so a single huge
        // one cannot blow the budget; nothing after it is shown.
        let mut lines = 0;
        for line in b {
            let cost = if lines == 0 { gap } else { 1 } + line.len();
            if prefix + body.len() + cost + MARKER_RESERVE > budget {
                break;
            }
            body.push_str(if lines == 0 { &sep[..gap] } else { "\n" });
            body.push_str(line);
            lines += 1;
        }
        if lines > 0 {
            body.push_str(&format!("\n    … {} more lines cut", b.len() - lines));
            partial = true;
        }
        break;
    }

    let shown = if partial {
        format!("{whole} of {} {unit} in full, 1 partially", blocks.len())
    } else {
        format!("{whole} of {} {unit}", blocks.len())
    };
    let notice = truncation_notice(&shown, "", full, token_budget, hint);
    join(&header, Some(&notice), sep, &[body])
}

/// A named part of an output that can be dropped whole when the output is cut.
#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub name: String,
    pub lines: Vec<String>,
}

/// Like `fit_blocks` for an output made of named sections, in order of importance.
/// When it has to be cut, trailing sections are dropped whole and named in the notice
/// (`; cut: a, b`), instead of stopping wherever the budget runs out. The first section
/// that does not fit is cut line by line only if what comes before it takes less than
/// three quarters of the room (or it is `ALL_TESTS`, whose long lines end after the last
/// name that fits), and the notice says how many of its lines were kept.
///
/// A section that writes nothing (no lines, or a single empty one) is neither counted nor
/// named as cut. A cut output stays within the budget as long as the notice alone does:
/// the header is clipped further when it would not leave room for the notice.
pub fn fit_sections(header: &str, sections: &[Section], token_budget: usize, hint: &str) -> String {
    fit_view(header, sections, None, token_budget, hint)
}

/// The whole answer a shorter view stands for.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Whole<'a> {
    /// The length of its text.
    pub bytes: usize,
    /// What the view leaves out of it, however long the view is.
    pub left_out: &'a [&'a str],
}

/// `fit_sections` for the sections of a view written in place of a `whole` answer: the
/// notice suggests the budget that shows that one, whatever the length of the view, and
/// names what the view leaves out before the sections cut.
pub(crate) fn fit_view(
    header: &str,
    sections: &[Section],
    whole: Option<Whole>,
    token_budget: usize,
    hint: &str,
) -> String {
    let header = clip(header, HEADER_MAX);
    let (sections, rendered): (Vec<&Section>, Vec<String>) = sections
        .iter()
        .map(|s| (s, s.lines.join("\n")))
        .filter(|(_, text)| !text.is_empty())
        .unzip();
    let all = join(&header, None, "\n", &rendered);
    let left_out = whole.map_or(&[][..], |w| w.left_out);
    if left_out.is_empty() && fits_whole(all.len(), token_budget) {
        return all;
    }

    let limit = token_budget.saturating_mul(CHARS_PER_TOKEN);
    let total: usize = sections.iter().map(|s| s.lines.len()).sum();
    let whole = whole.map_or(all.len(), |w| w.bytes);
    // The notice and the newline after it.
    let longest = longest_sections_notice(total, whole, token_budget, hint);
    let reserve = NOTICE_RESERVE.max(longest + 1);
    let header = clip_or_drop(&header, limit.saturating_sub(reserve + 1));
    let prefix = if header.is_empty() {
        0
    } else {
        header.len() + 1
    };
    let room = limit.saturating_sub(reserve).saturating_sub(prefix);
    let mut body = String::new();
    let mut shown = 0;
    let mut kept = 0;
    for (s, text) in sections.iter().zip(&rendered) {
        if !push_within(&mut body, text, room) {
            break;
        }
        shown += s.lines.len();
        kept += 1;
    }

    let mut cut: Vec<String> = left_out.iter().map(|s| s.to_string()).collect();
    if let Some(s) = sections.get(kept) {
        let names = s.name == ALL_TESTS;
        let (mut lines, mut part) = (0, false);
        if names || cuts_by_line(body.len(), room) {
            lines = s
                .lines
                .iter()
                .take_while(|l| push_within(&mut body, l, room))
                .count();
        }
        if names {
            part = s
                .lines
                .get(lines)
                .and_then(|l| first_files(l, room.saturating_sub(body.len() + 1)))
                .is_some_and(|l| push_within(&mut body, &l, room));
        }
        shown += lines;
        let name = clip(&s.name, SECTION_NAME_MAX);
        cut.push(match (lines, part) {
            (0, false) => name,
            (0, true) => format!("{name} (partly kept)"),
            (n, _) => format!("{name} ({n} of {} lines kept)", s.lines.len()),
        });
        let dropped = &sections[kept + 1..];
        cut.extend(dropped.iter().map(|s| clip(&s.name, SECTION_NAME_MAX)));
    }

    let shown = format!("{shown} of {total} lines");
    let cut = format!("; cut: {}", clip(&name_list(&cut), CUT_NAMES_MAX));
    let notice = truncation_notice(&shown, &cut, whole, token_budget, hint);
    join(&header, Some(&notice), "\n", &[body])
}

/// Whether `fit_sections` shows the section `name` whole, given that its notice stays
/// within `NOTICE_RESERVE`.
pub(crate) fn keeps_whole(sections: &[Section], name: &str, token_budget: usize) -> bool {
    let written = |sections: &[Section]| {
        let lines = sections.iter().filter(|s| s.lines != [""]);
        let bytes: usize = lines.flat_map(|s| &s.lines).map(|l| l.len() + 1).sum();
        bytes.saturating_sub(1)
    };
    let upto = sections.iter().position(|s| s.name == name);
    let upto = upto.map_or(sections.len(), |i| i + 1);
    let room = token_budget.saturating_mul(CHARS_PER_TOKEN);
    fits_whole(written(sections), token_budget)
        || written(&sections[..upto]) <= room.saturating_sub(NOTICE_RESERVE)
}

/// Whether a section that does not fit is still cut line by line, given how much of the
/// `room` the sections before it take: only below `PARTIAL_BELOW_QUARTERS` of it.
fn cuts_by_line(used: usize, room: usize) -> bool {
    (used as u128) * 4 < (room as u128) * PARTIAL_BELOW_QUARTERS
}

/// The files of a long line (`dir: a.ts, b.ts, …`) that fit within `max` bytes, with the
/// mark of the cut: one line can name every test file of a directory, too many to lose
/// together. `None` for a line of ordinary length, or when no name fits.
fn first_files(line: &str, max: usize) -> Option<String> {
    const MARK: &str = ", …";
    if line.len() <= INLINE_MAX {
        return None;
    }
    let mut end = max.checked_sub(MARK.len())?.min(line.len());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let names = line.find(": ")? + 2;
    // A name that ends exactly there is whole.
    let mut kept = line.get(names..end)?;
    if !line[end..].starts_with(", ") {
        kept = kept.rsplit_once(", ")?.0;
    }
    // A name can hold the separator: what has no extension is the first half of one.
    while !kept.rsplit(", ").next()?.contains('.') {
        kept = kept.rsplit_once(", ")?.0;
    }
    Some(format!("{}{kept}{MARK}", &line[..names]))
}

/// The length of the longest notice `fit_sections` can write for an output of `total`
/// lines and `full` bytes: every line shown and the list of cut names at its maximum.
fn longest_sections_notice(total: usize, full: usize, token_budget: usize, hint: &str) -> usize {
    let shown = format!("{total} of {total} lines");
    let cut = format!("; cut: {}", "x".repeat(CUT_NAMES_MAX));
    truncation_notice(&shown, &cut, full, token_budget, hint).len()
}

/// `s` clipped to `max` bytes, or nothing when not even the mark of the cut fits.
fn clip_or_drop(s: &str, max: usize) -> String {
    Some(clip(s, max))
        .filter(|c| c.len() <= max)
        .unwrap_or_default()
}

/// Appends `text` to `body` on a new line if the result stays within `room` bytes.
fn push_within(body: &mut String, text: &str, room: usize) -> bool {
    let gap = usize::from(!body.is_empty());
    if body.len() + gap + text.len() > room {
        return false;
    }
    if gap == 1 {
        body.push('\n');
    }
    body.push_str(text);
    true
}

/// `a, b and 3 more`, within `CUT_NAMES_MAX` bytes.
fn name_list(names: &[String]) -> String {
    const MORE_RESERVE: usize = 16;
    let mut out = String::new();
    for (i, name) in names.iter().enumerate() {
        if i > 0 && out.len() + 2 + name.len() + MORE_RESERVE > CUT_NAMES_MAX {
            out.push_str(&format!(" and {} more", names.len() - i));
            break;
        }
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(name);
    }
    out
}

/// `header`, optional notice and blocks, skipping empty parts.
fn join(header: &str, notice: Option<&str>, sep: &str, blocks: &[String]) -> String {
    let mut out = String::from(header);
    if let Some(n) = notice {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(n);
    }
    for b in blocks.iter().filter(|b| !b.is_empty()) {
        if !out.is_empty() {
            out.push_str(sep);
        }
        out.push_str(b);
    }
    out
}

/// Cuts `s` to at most `max` bytes on a char boundary, marking the cut.
pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// `v` as compact text if it is returned whole for `token_budget` (what `fit_value`
/// then returns): within the budget or its soft margin.
pub fn whole_value(v: &Value, token_budget: usize) -> Option<String> {
    let text = to_lines(v).join("\n");
    fits_whole(text.len(), token_budget).then_some(text)
}

/// Renders a JSON result as compact YAML-like text cut to the budget. The top-level
/// fields of an object are its sections: see `fit_sections`.
pub fn fit_value(v: &Value, token_budget: usize, hint: &str) -> String {
    if let Value::Object(m) = v {
        return fit_sections("", &sections(m), token_budget, hint);
    }
    let blocks: Vec<Vec<String>> = to_lines(v).into_iter().map(|l| vec![l]).collect();
    fit_blocks("", &blocks, token_budget, "lines", hint)
}

/// One section per field, named after it, with the lines `to_lines` writes for it.
pub fn sections(m: &Map<String, Value>) -> Vec<Section> {
    m.iter()
        .map(|(k, v)| {
            let mut lines = Vec::new();
            write_field(k, v, 0, &mut lines);
            Section {
                name: k.clone(),
                lines,
            }
        })
        .collect()
}

/// YAML-like lines: no quotes or braces, short scalar collections on one line,
/// multi-line strings as indented blocks. Object field order is preserved.
pub fn to_lines(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match v {
        Value::Object(m) => write_fields(m, 0, &mut out),
        Value::Array(a) => a.iter().for_each(|item| write_item(item, 0, &mut out)),
        scalar => push_scalar("", scalar, 0, &mut out),
    }
    out
}

fn pad(indent: usize) -> String {
    " ".repeat(indent)
}

fn scalar_str(v: &Value) -> String {
    match v {
        Value::String(s) if s.is_empty() => "\"\"".to_string(),
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

fn is_scalar(v: &Value) -> bool {
    !matches!(v, Value::Array(_) | Value::Object(_))
}

fn is_multiline(v: &Value) -> bool {
    matches!(v, Value::String(s) if s.contains(['\n', '\r']))
}

/// `prefix` is `"key: "` or `"- "`.
fn push_scalar(prefix: &str, v: &Value, indent: usize, out: &mut Vec<String>) {
    if is_multiline(v) {
        out.push(format!("{}{prefix}|", pad(indent)));
        // Keep blank and trailing lines: they are part of the value.
        let text = scalar_str(v).replace("\r\n", "\n").replace('\r', "\n");
        for line in text.split('\n') {
            out.push(format!("{}{line}", pad(indent + 2)));
        }
    } else {
        out.push(format!("{}{prefix}{}", pad(indent), scalar_str(v)));
    }
}

/// `a: 1; b: x` for objects of short scalars (`;` because values such as signatures
/// contain commas), `a, b` for arrays of single-word scalars.
fn inline(v: &Value) -> Option<String> {
    let s = match v {
        // Values containing the separator or braces would make the line ambiguous.
        Value::Object(m)
            if m.values().all(|x| {
                is_scalar(x) && !is_multiline(x) && !scalar_str(x).contains(['{', '}', ';'])
            }) =>
        {
            m.iter()
                .map(|(k, x)| format!("{k}: {}", scalar_str(x)))
                .collect::<Vec<_>>()
                .join("; ")
        }
        Value::Array(a)
            if a.iter().all(|x| {
                is_scalar(x) && !scalar_str(x).contains(|c: char| c == ',' || c.is_whitespace())
            }) =>
        {
            a.iter().map(scalar_str).collect::<Vec<_>>().join(", ")
        }
        _ => return None,
    };
    (s.len() <= INLINE_MAX).then_some(s)
}

fn write_fields(m: &Map<String, Value>, indent: usize, out: &mut Vec<String>) {
    for (k, v) in m {
        write_field(k, v, indent, out);
    }
}

/// The array of names written on one line whatever they hold: keys of constants can be any
/// string. Its length is limited where it is made.
const NAME_LIST: &str = "fields";

/// `name` as an item of `NAME_LIST`: quoted when it would not read as one item.
pub fn listed_name(name: &str) -> String {
    let splits =
        |c: char| c.is_whitespace() || c.is_control() || matches!(c, ',' | '[' | ']' | '"');
    if name.is_empty() || name.contains(splits) {
        Value::from(name).to_string()
    } else {
        name.to_string()
    }
}

/// The items of the field `k` on one line, if it is a `NAME_LIST`.
fn names_line(k: &str, items: &[Value]) -> Option<String> {
    if k != NAME_LIST {
        return None;
    }
    let names: Option<Vec<String>> = items.iter().map(|v| v.as_str().map(listed_name)).collect();
    Some(names?.join(", "))
}

fn write_field(k: &str, v: &Value, indent: usize, out: &mut Vec<String>) {
    match v {
        Value::Array(a) if a.is_empty() => out.push(format!("{}{k}: []", pad(indent))),
        Value::Object(o) if o.is_empty() => out.push(format!("{}{k}: {{}}", pad(indent))),
        Value::Array(a) => match names_line(k, a).or_else(|| inline(v)) {
            Some(s) => out.push(format!("{}{k}: [{s}]", pad(indent))),
            None => {
                out.push(format!("{}{k}:", pad(indent)));
                a.iter().for_each(|item| write_item(item, indent + 2, out));
            }
        },
        Value::Object(o) => match inline(v) {
            Some(s) => out.push(format!("{}{k}: {{{s}}}", pad(indent))),
            None => {
                out.push(format!("{}{k}:", pad(indent)));
                write_fields(o, indent + 2, out);
            }
        },
        scalar => push_scalar(&format!("{k}: "), scalar, indent, out),
    }
}

fn write_item(item: &Value, indent: usize, out: &mut Vec<String>) {
    match item {
        Value::Object(m) if m.is_empty() => out.push(format!("{}- {{}}", pad(indent))),
        Value::Object(m) => {
            if let Some(s) = inline(item) {
                out.push(format!("{}- {s}", pad(indent)));
                return;
            }
            // First field on the dash line, the others aligned under it.
            let start = out.len();
            write_fields(m, indent + 2, out);
            if let Some(first) = out.get_mut(start) {
                first.replace_range(indent..indent + 2, "- ");
            }
        }
        Value::Array(a) => match inline(item) {
            Some(s) => out.push(format!("{}- [{s}]", pad(indent))),
            None => {
                out.push(format!("{}-", pad(indent)));
                a.iter().for_each(|x| write_item(x, indent + 2, out));
            }
        },
        scalar => push_scalar("- ", scalar, indent, out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn field_names_stay_on_one_line() {
        let names = [
            "a-b",
            "a b",
            "a,b",
            "a\nb",
            "",
            "[x]",
            "a\"b",
            "dark::ink",
            "…(+5)",
        ];
        assert_eq!(
            to_lines(&json!({ "fields": names })),
            [r#"fields: [a-b, "a b", "a,b", "a\nb", "", "[x]", "a\"b", dark::ink, …(+5)]"#]
        );
        // Other lists, and fields with their signatures, keep an item per line.
        assert_eq!(
            to_lines(&json!({ "doc": ["a b"], "fields": [{ "name": "a b" }] })),
            ["doc:", "  - a b", "fields:", "  - name: a b"]
        );
    }

    #[test]
    fn renders_compact_yaml_like_text() {
        let v = json!({
            "id": "a.rs::f",
            "lines": "1-3",
            "outgoing": { "calls": ["a.rs::g", { "id": "b.rs::h", "count": 2 }] },
            "empty": [],
            "code": "fn f() {\n    g();\n}",
        });
        assert_eq!(
            to_lines(&v),
            vec![
                "id: a.rs::f",
                "lines: 1-3",
                "outgoing:",
                "  calls:",
                "    - a.rs::g",
                "    - id: b.rs::h; count: 2",
                "empty: []",
                "code: |",
                "  fn f() {",
                "      g();",
                "  }",
            ]
        );
    }

    #[test]
    fn nested_list_items_keep_alignment() {
        let v = json!([{ "file": "a.rs", "deps": [{ "id": "x", "long": "y".repeat(200) }] }]);
        let lines = to_lines(&v);
        assert_eq!(lines[0], "- file: a.rs");
        assert_eq!(lines[1], "  deps:");
        assert!(lines[2].starts_with("    - id: x"), "{lines:?}");
        assert!(lines[3].starts_with("      long: yyy"), "{lines:?}");
    }

    #[test]
    fn value_cut_respects_budget_and_announces_it() {
        let v =
            json!({ "items": (0..500).map(|i| format!("item number {i}")).collect::<Vec<_>>() });
        let out = fit_value(&v, 200, "narrow it");
        assert!(out.len() <= 200 * CHARS_PER_TOKEN, "{}", out.len());
        assert!(out.starts_with("[!] TRUNCATED: showing"), "{out}");
        assert!(out.contains("narrow it"));
        assert!(!fit_value(&json!({ "a": 1 }), 200, "").contains("TRUNCATED"));
    }

    #[test]
    fn rendering_is_unambiguous() {
        let v = json!({
            "sig": { "id": "a", "signature": "fn f(x: [u8; 4])" },
            "items": [{}, ""],
            "text": "a\n\nb\n",
        });
        assert_eq!(
            to_lines(&v),
            vec![
                "sig:",
                "  id: a",
                "  signature: fn f(x: [u8; 4])",
                "items:",
                "  - {}",
                "  - \"\"",
                "text: |",
                "  a",
                "  ",
                "  b",
                "  ",
            ]
        );
    }

    /// The exact-length accounting: whatever the shape, the output fits the budget and
    /// the suggested budget shows everything.
    #[test]
    fn suggested_budget_always_shows_all() {
        let suggested = |out: &str| -> Option<usize> {
            out.split("token_budget=")
                .nth(1)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        };
        let shapes: Vec<Vec<Vec<String>>> = vec![
            vec![vec!["x".repeat(700)]],
            vec![vec!["a".repeat(33), "b".into()]],
            (0..3000).map(|i| vec![format!("f{i}")]).collect(),
            (0..50)
                .map(|i| vec![format!("node {i}"), "    calls → y".into()])
                .collect(),
        ];
        for unit in ["nodes", "lines"] {
            for blocks in &shapes {
                for budget in [200, 333, 1000, 5000] {
                    let out = fit_blocks("Question: q", blocks, budget, unit, "narrow");
                    // A cut output stays within the budget, a whole one within the margin.
                    let cut = out.contains("TRUNCATED");
                    assert!(
                        fits_whole(out.len(), budget) && !(cut && over(&out, budget)),
                        "{unit} {budget}: {}",
                        out.len()
                    );
                    if let Some(s) = suggested(&out) {
                        let all = fit_blocks("Question: q", blocks, s, unit, "narrow");
                        assert!(!all.contains("TRUNCATED"), "{unit} {budget} -> {s}");
                    }
                    assert!(!out.contains("… 0 more lines"), "{out}");
                }
            }
        }
    }

    /// Whether `out` is longer than the budget itself, margin excluded.
    fn over(out: &str, budget: usize) -> bool {
        out.len() > budget * CHARS_PER_TOKEN
    }

    /// `n` one-line blocks whose text, joined by newlines, is exactly `len` bytes.
    fn lines_of(len: usize, n: usize) -> Vec<Vec<String>> {
        let each = (len + 1) / n - 1;
        let last = len - (each + 1) * (n - 1);
        let mut lines = vec![vec!["x".repeat(each)]; n - 1];
        lines.push(vec!["y".repeat(last)]);
        assert_eq!(lines.concat().join("\n").len(), len);
        lines
    }

    #[test]
    fn soft_margin_returns_near_misses_whole() {
        let hard = DEFAULT_TOKEN_BUDGET * CHARS_PER_TOKEN;
        // The near misses measured in the field, then the edge of the margin.
        for percent in [0, 6, 10, 12, 21, 25] {
            let len = hard + hard * percent / 100;
            let blocks = lines_of(len, 100);
            let out = fit_blocks("", &blocks, DEFAULT_TOKEN_BUDGET, "lines", "narrow");
            assert_eq!(out.len(), len, "{percent}% over");
            assert!(!out.contains("TRUNCATED"), "{percent}% over");
        }
        // One byte past the margin: cut as before, within the budget itself.
        let len = hard + hard / 4 + 1;
        let out = fit_blocks(
            "",
            &lines_of(len, 100),
            DEFAULT_TOKEN_BUDGET,
            "lines",
            "narrow",
        );
        assert!(
            out.starts_with("[!] TRUNCATED: showing 7") && out.contains(" of 100 lines (~2000-"),
            "{}",
            &out[..120]
        );
        assert!(out.contains("token_budget=2501 would show all; or narrow."));
        assert!(!over(&out, DEFAULT_TOKEN_BUDGET), "{}", out.len());
    }

    #[test]
    fn soft_margin_applies_to_values_and_sections() {
        // 31 bytes a line, newline included.
        let items = |n: usize| -> Vec<String> { (0..n).map(|i| format!("{i:026}")).collect() };
        let value = |n: usize| json!({ "items": items(n) });
        let len = |n: usize| to_lines(&value(n)).join("\n").len();
        // 24 lines and the `items:` line: exactly the 750 bytes a 200-token budget allows.
        assert_eq!((len(24), len(25)), (750, 781));
        assert!(whole_value(&value(24), 200).is_some());
        assert!(whole_value(&value(25), 200).is_none());
        assert!(!fit_value(&value(24), 200, "narrow").contains("TRUNCATED"));
        let cut = fit_value(&value(25), 200, "narrow");
        assert!(cut.starts_with("[!] TRUNCATED"), "{cut}");
        assert!(!over(&cut, 200), "{}", cut.len());
    }

    #[test]
    fn margin_stops_at_the_maximum_budget() {
        let max = MAX_TOKEN_BUDGET * CHARS_PER_TOKEN;
        assert!(fits_whole(max, MAX_TOKEN_BUDGET));
        assert!(!fits_whole(max + 1, MAX_TOKEN_BUDGET));
        // A budget near the maximum gets only the part of the margin below it.
        assert!(fits_whole(max, 90_000));
        assert!(!fits_whole(max + 1, 90_000));
        // The minimum budget gets the whole margin: 600 bytes and a quarter more.
        assert!(fits_whole(750, MIN_TOKEN_BUDGET) && !fits_whole(751, MIN_TOKEN_BUDGET));
        assert!(fits_whole(usize::MAX, usize::MAX));
    }

    fn section(name: &str, lines: usize) -> Section {
        Section {
            name: name.into(),
            lines: (0..lines).map(|i| format!("{name} line {i:04}")).collect(),
        }
    }

    #[test]
    fn cut_drops_whole_trailing_sections_and_names_them() {
        // 500 tokens: 1500 bytes, 1200 of them for the body; the first two sections
        // take more than three quarters of it.
        let parts = [
            section("summary", 5),
            section("direct", 50),
            section("indirect", 80),
            section("tests", 3),
        ];
        let out = fit_sections("H", &parts, 500, "narrow");
        let notice = out.lines().nth(1).unwrap();
        assert_eq!(
            notice,
            "[!] TRUNCATED: showing 55 of 138 lines (~500-token budget); cut: indirect, tests. \
             token_budget=837 would show all; or narrow."
        );
        // `direct` ends whole and nothing of the dropped sections is shown.
        assert!(out.ends_with("direct line 0049"), "{out}");
        assert!(!out.contains("indirect line") && !out.contains("tests line"));
        assert!(!over(&out, 500), "{}", out.len());
        let all = fit_sections("H", &parts, 837, "narrow");
        assert!(!all.contains("TRUNCATED") && all.ends_with("tests line 0002"));
    }

    #[test]
    fn a_section_too_long_on_its_own_is_cut_by_line() {
        let parts = [
            section("count", 1),
            section("results", 400),
            section("notes", 2),
        ];
        let out = fit_sections("", &parts, 500, "narrow");
        let notice = out.lines().next().unwrap();
        assert!(
            notice.contains("; cut: results (") && notice.contains(" of 400 lines kept), notes. "),
            "{notice}"
        );
        assert!(out.contains("results line 0000") && !out.contains("notes line"));
        assert!(!over(&out, 500), "{}", out.len());
        // Once most of the room is used, the next section is dropped instead.
        let parts = [section("first", 60), section("second", 400)];
        let out = fit_sections("", &parts, 500, "narrow");
        assert!(out.contains("; cut: second. "), "{out}");
        assert!(out.ends_with("first line 0059"), "{out}");
    }

    #[test]
    fn a_long_line_of_tests_is_cut_after_the_last_name_that_fits() {
        let names: Vec<String> = (0..300).map(|i| format!("t{i:03}.ts")).collect();
        let named = |name: &str| Section {
            name: name.into(),
            lines: vec!["tests:".into(), format!("  lib: {}", names.join(", "))],
        };
        let tests = named(ALL_TESTS);
        let out = fit_sections("", &[tests.clone(), section("detail", 9)], 300, "narrow");
        assert!(!over(&out, 300), "{}", out.len());
        assert!(
            out.contains("; cut: tests_by_directory (1 of 2 lines kept), detail. "),
            "{out}"
        );
        let last = out.lines().last().unwrap();
        assert!(last.starts_with("  lib: t000.ts, t001.ts, "), "{out}");
        assert!(last.ends_with(".ts, …") && last.len() > 400, "{out}");

        // The only line of its section.
        let alone = Section {
            name: ALL_TESTS.into(),
            lines: tests.lines[1..].to_vec(),
        };
        let out = fit_sections("", &[alone], 300, "narrow");
        assert!(
            out.contains("; cut: tests_by_directory (partly kept). "),
            "{out}"
        );

        // It takes the room left, however little; any other section keeps whole lines.
        let out = fit_sections("", &[section("first", 60), tests], 500, "narrow");
        assert!(out.ends_with(".ts, …"), "{out}");
        let out = fit_sections("", &[named("notes")], 300, "narrow");
        assert!(out.ends_with("\ntests:"), "{out}");

        // Exact ends, characters of several bytes, and lines left alone.
        let line = format!("d: {}", names[..30].join(", "));
        let cut_at = |bytes: usize| first_files(&line, bytes + ", …".len());
        assert_eq!(cut_at(10).unwrap(), "d: t000.ts, …");
        assert_eq!(cut_at(18).unwrap(), "d: t000.ts, …");
        assert_eq!(cut_at(19).unwrap(), "d: t000.ts, t001.ts, …");
        assert_eq!(cut_at(9), None);
        assert_eq!(first_files(&line, 2), None);
        let wide = format!("d: {}", vec!["漢字.ts"; 60].join(", "));
        for max in 0..60 {
            assert!(first_files(&wide, max).is_none_or(|s| s.len() <= max));
        }
        assert_eq!(first_files("d: a.ts, b.ts", 11), None);
        // Half a name with a comma in it is not taken for a file.
        let commas = format!("d: a.ts, one, two.ts, {}", names[..30].join(", "));
        assert_eq!(first_files(&commas, 20).unwrap(), "d: a.ts, …");
        assert_eq!(first_files(&commas, 25).unwrap(), "d: a.ts, one, two.ts, …");
        let first = format!("d: one, two.ts, {}", names[..30].join(", "));
        assert_eq!(first_files(&first, 15), None);
    }

    #[test]
    fn cut_section_names_fit_the_notice() {
        let mut parts = vec![section("head", 30)];
        parts.extend((0..80).map(|i| section(&format!("section_number_{i}"), 20)));
        let out = fit_sections("", &parts, 200, "narrow");
        let notice = out.lines().next().unwrap();
        assert!(notice.contains(" more. token_budget="), "{notice}");
        assert!(notice.len() <= NOTICE_RESERVE, "{}", notice.len());
        assert!(!over(&out, 200), "{}", out.len());
    }

    #[test]
    fn a_section_is_cut_by_line_below_three_quarters_of_the_room() {
        // 500 tokens without a header: 1200 bytes of room, 900 of them the threshold.
        let cut_after = |used: usize| {
            let first = Section {
                name: "first".into(),
                lines: vec!["f".repeat(used)],
            };
            fit_sections("", &[first, section("second", 400)], 500, "narrow")
        };
        let below = cut_after(899);
        assert!(below.contains("; cut: second ("), "{below}");
        assert!(below.contains(" of 400 lines kept). "), "{below}");
        assert!(below.contains("second line 0000"), "{below}");
        assert!(!over(&below, 500), "{}", below.len());
        let at = cut_after(900);
        assert!(at.contains("showing 1 of 401 lines"), "{at}");
        assert!(at.contains("; cut: second. "), "{at}");
        assert!(!at.contains("second line"), "{at}");
        assert!(cuts_by_line(0, 1) && !cuts_by_line(0, 0));
        assert!(cuts_by_line(2, 3) && !cuts_by_line(3, 4));
        assert!(cuts_by_line(usize::MAX / 2, usize::MAX));
    }

    #[test]
    fn empty_sections_are_neither_shown_nor_cut() {
        // A section whose only line is empty writes nothing either.
        let blank = |name: &str| Section {
            name: name.into(),
            lines: vec![String::new()],
        };
        let parts = [
            blank("leading"),
            section("count", 5),
            section("skipped", 0),
            blank("blank"),
            section("results", 400),
            section("warnings", 0),
            section("notes", 2),
        ];
        let filled: Vec<Section> = parts
            .iter()
            .filter(|s| !s.lines.join("\n").is_empty())
            .cloned()
            .collect();
        for budget in [200, 500, 5000] {
            let out = fit_sections("", &parts, budget, "narrow");
            assert_eq!(out, fit_sections("", &filled, budget, "narrow"), "{budget}");
            assert!(
                !out.contains("\n\n") && !out.starts_with('\n'),
                "{budget}: {out}"
            );
        }
        let out = fit_sections("", &parts, 500, "narrow");
        let notice = out.lines().next().unwrap();
        // The count is the lines written under the notice.
        let written = out.lines().count() - 1;
        assert!(
            notice.starts_with(&format!("[!] TRUNCATED: showing {written} of 407 lines ")),
            "{notice}"
        );
        assert!(
            ["skipped", "warnings", "blank", "leading"]
                .iter()
                .all(|name| !notice.contains(name)),
            "{notice}"
        );
        // Past the cut too: an empty section is not named as cut.
        let parts = [
            section("first", 60),
            section("second", 400),
            section("none", 0),
            blank("blank"),
        ];
        let out = fit_sections("", &parts, 500, "narrow");
        assert!(out.contains("; cut: second. "), "{out}");
    }

    #[test]
    fn cut_sections_stay_within_the_budget_whatever_the_header_and_hint() {
        let mut parts = vec![section("head", 30)];
        parts.extend((0..80).map(|i| section(&format!("section_number_{i}"), 20)));
        let long_hint = "narrow the request ".repeat(12);
        for header_len in [0, 1, 250, 299, 300, 316, 399, 400, 401, 2000] {
            for header in ["h".repeat(header_len), "漢".repeat(header_len / 3)] {
                for hint in ["narrow", long_hint.as_str()] {
                    for budget in [200, 234, 333, 500] {
                        let out = fit_sections(&header, &parts, budget, hint);
                        assert!(out.contains("[!] TRUNCATED"), "{header_len} {budget}");
                        assert!(
                            !over(&out, budget),
                            "header {header_len}, budget {budget}, hint {}: {}",
                            hint.len(),
                            out.len()
                        );
                    }
                }
            }
        }
        // The header gives way to the notice only when the budget asks for it.
        let header = "h".repeat(2000);
        let tight = fit_sections(&header, &parts, 200, "narrow");
        let (first, notice) = tight.split_once('\n').unwrap();
        assert!(first.len() < HEADER_MAX && first.ends_with('…'), "{first}");
        assert!(notice.starts_with("[!] TRUNCATED"), "{notice}");
        let roomy = fit_sections(&header, &parts, 500, "narrow");
        assert_eq!(roomy.lines().next().unwrap().len(), HEADER_MAX);
        assert!(roomy.contains("head line 0000"), "{roomy}");
    }

    #[test]
    fn value_sections_follow_the_top_level_fields() {
        let v = json!({ "id": "a", "calls": ["x y", "z"], "empty": [] });
        let Value::Object(m) = &v else { unreachable!() };
        let parts = sections(m);
        let names: Vec<&str> = parts.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["id", "calls", "empty"]);
        assert_eq!(parts[1].lines, ["calls:", "  - x y", "  - z"]);
        let joined: Vec<String> = parts.into_iter().flat_map(|s| s.lines).collect();
        assert_eq!(joined, to_lines(&v));
    }

    #[test]
    fn long_headers_are_clipped_and_huge_outputs_say_so() {
        let header = "漢".repeat(500);
        let out = fit_blocks(
            &header,
            &vec![vec!["x".to_string()]; 10],
            200,
            "nodes",
            "narrow",
        );
        assert!(out.len() <= 600, "{}", out.len());
        let huge: Vec<Vec<String>> = (0..40_000).map(|i| vec![format!("line {i:08}")]).collect();
        let out = fit_blocks("", &huge, 1000, "lines", "narrow");
        assert!(
            out.contains("exceeds the max token_budget=100000"),
            "{}",
            &out[..200]
        );
    }

    #[test]
    fn budget_holds_for_one_huge_block() {
        let mut block = vec!["hub".to_string()];
        block.extend((0..1500).map(|i| format!("    called_by ← caller_{i}")));
        let out = fit_blocks("H", &[block], 200, "nodes", "narrow");
        assert!(out.len() <= 200 * CHARS_PER_TOKEN, "{}", out.len());
        assert!(
            out.contains("1 partially") && out.contains("more lines cut"),
            "{out}"
        );
        let small = fit_blocks("H", &[vec!["a".into()]], usize::MAX, "nodes", "");
        assert!(!small.contains("TRUNCATED"));
    }
}
