//! Single-line previews. Bound work by displayed bytes, even for
//! large scripts. Escape terminal controls without guessing which text is secret.
use serde_json::Value;
use std::fmt::Write;

fn append(out: &mut String, text: &str, limit: usize) {
    let end = out.len() + limit;
    for c in text.chars() {
        let before = out.len();
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => {
                let _ = write!(out, "{}", c.escape_unicode());
            }
            c if c.is_control() => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            _ => out.push(c),
        }
        if out.len() > end {
            out.truncate(before);
            out.push('…');
            break;
        }
    }
}

fn quoted(out: &mut String, text: &str, limit: usize) {
    out.push_str(" \"");
    append(out, text, limit);
    out.push('"');
}

// Use the browser parser's verbs. Describe targets, never copy form values,
// clipboard contents, file data or returned page bodies.
fn browser(op: &str, p: &Value, out: &mut String) {
    match op {
        "browser_do" => {
            let Some(steps) = p["steps"].as_array() else {
                return;
            };
            for (i, step) in steps.iter().take(4).enumerate() {
                if i != 0 {
                    out.push_str(", ");
                }
                let Some((verb, target)) = crate::browser::STEP_VERBS
                    .iter()
                    .find_map(|&k| step.get(k).map(|t| (k, t)))
                else {
                    out.push('?');
                    continue;
                };
                out.push_str(verb);
                if matches!(
                    verb,
                    "open"
                        | "click"
                        | "hover"
                        | "fill"
                        | "select"
                        | "check"
                        | "drag"
                        | "upload"
                        | "tab"
                ) && let Some(name) = target["name"].as_str().or_else(|| target.as_str())
                {
                    quoted(out, name, 96);
                }
            }
            if steps.len() > 4 {
                let _ = write!(out, ", … (+{})", steps.len() - 4);
            }
        }
        "browser_read" => append(out, p["what"].as_str().unwrap_or("page"), 64),
        "browser_see" => out.push_str("screenshot"),
        "browser_files" => out.push_str("list"),
        "browser_human" => {
            if let Some(action) = p["action"].as_str() {
                append(out, action, 48)
            }
        }
        _ => {}
    }
}

pub(super) fn describe(op: &str, p: &Value) -> Option<String> {
    let root = p["root"].as_str().unwrap_or("");
    let prefix = |out: &mut String| {
        if !root.is_empty() {
            append(out, root, 64);
            out.push_str(":/");
        }
    };
    let mut out = String::with_capacity(64);
    match op {
        "list_mcp_tools" | "call_mcp_tool" => {
            append(&mut out, p["server"].as_str()?, 64);
            if let Some(tool) = p["tool"].as_str() {
                out.push('/');
                append(&mut out, tool, 128);
            }
        }
        op if op.starts_with("browser_") => browser(op, p, &mut out),
        "start_process" => {
            if let Some(cwd) = p["cwd"].as_str().filter(|s| !matches!(*s, "." | "")) {
                prefix(&mut out);
                append(&mut out, cwd, 256);
                out.push_str("  $ ");
            }
            append(&mut out, p["command"].as_str()?, 512);
        }
        "read_multiple_files" => {
            let paths = p["paths"].as_array()?;
            prefix(&mut out);
            for (i, path) in paths.iter().take(3).enumerate() {
                if i != 0 {
                    out.push_str(", ");
                }
                append(&mut out, path.as_str()?, 160);
            }
            if paths.len() > 3 {
                out.push_str(", …");
            }
        }
        "move_file" => {
            prefix(&mut out);
            append(&mut out, p["source"].as_str()?, 256);
            out.push_str(" → ");
            prefix(&mut out);
            append(&mut out, p["destination"].as_str()?, 256);
        }
        _ => {
            prefix(&mut out);
            if let Some(path) = p["path"].as_str().filter(|s| *s != ".") {
                append(&mut out, path, 512);
            }
        }
    }
    if matches!(op, "start_search" | "search_files")
        && let Some(query) = p["query"].as_str()
    {
        quoted(&mut out, query, 192);
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn browser_preview_only_describes_first_four_actions() {
        let p = json!({"steps":[{"open":"https://example.test/"},{"fill":{"name":"Name"},"text":"private-marker"},{"click":{"name":"Save\nNow"}},{"pause":true},{"close":true}]});
        assert_eq!(
            describe("browser_do", &p).unwrap(),
            r#"open "https://example.test/", fill "Name", click "Save\nNow", pause, … (+1)"#
        );
        assert_eq!(
            describe("browser_read", &json!({"what":"tabs"})).unwrap(),
            "tabs"
        );
    }
    #[test]
    fn literal_arguments_and_bounded_single_line() {
        let cmd = "cat .env | grep 'token=' && echo \"$HOME\"";
        assert_eq!(
            describe("start_process", &json!({"command":cmd})).as_deref(),
            Some(cmd)
        );
        assert_eq!(
            describe(
                "move_file",
                &json!({"root":"work","source":".ssh/config","destination":"备份\n\x1b[2J"})
            )
            .as_deref(),
            Some("work:/.ssh/config → work:/备份\\n\\x1b[2J")
        );
        let s = describe("start_process", &json!({"command":"文".repeat(100000)})).unwrap();
        assert!(s.ends_with('…') && s.len() <= 515);
    }
}
