use std::collections::HashMap;
use std::process::Command;

fn git(args: &[&str]) -> Result<String, String> {
    let output = Command::new("git").current_dir(super::root()).args(args).output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

pub(super) fn check() -> Result<(), String> {
    let base = std::env::var("RSIM_COMMENT_BASE").unwrap_or_else(|_| "HEAD".to_owned());
    let diff = git(&["diff", "--name-status", "-z", "--find-renames", "--diff-filter=AMR", "--end-of-options", &base, "--", "*.rs"])?;
    let mut entries = diff.split_terminator('\0');
    let mut files = Vec::new();
    while let Some(status) = entries.next() {
        let old = entries.next().ok_or("missing diff path")?;
        let path = if status.starts_with('R') { entries.next().ok_or("missing rename path")? } else { old };
        files.push((path, (status != "A").then_some(old)));
    }
    let untracked = git(&["ls-files", "--others", "--exclude-standard", "-z", "--", "*.rs"])?;
    files.extend(untracked.split_terminator('\0').map(|path| (path, None)));
    let mut errors = Vec::new();
    for (path, old) in files {
        let file = super::root().join(path);
        if file.is_symlink() {
            continue;
        }
        let before = match old {
            Some(name) => git(&["show", &format!("{base}:{name}")])?,
            None => String::new(),
        };
        let after = std::fs::read_to_string(file).map_err(|e| format!("{path}: {e}"))?;
        for line in violations(&before, &after) {
            errors.push(format!("{path}:{line}: new Rust comment"));
        }
    }
    if errors.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{}\nPrefer clear code. Only standalone // SAFETY: or // INVARIANT: reasons (max 120 characters) are allowed.",
        errors.join("\n")
    ))
}

fn violations(before: &str, after: &str) -> Vec<usize> {
    let mut existing = HashMap::<String, usize>::new();
    for (_, text) in disallowed(before) {
        *existing.entry(text).or_default() += 1;
    }
    let mut lines = Vec::new();
    for (line, text) in disallowed(after) {
        let count = existing.entry(text).or_default();
        if *count == 0 {
            lines.push(line);
        } else {
            *count -= 1;
        }
    }
    lines
}

fn disallowed(source: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    let mut chars = source.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        match ch {
            'r' if source[start + 1..].trim_start_matches('#').starts_with('"') => {
                let hashes = chars.by_ref().take_while(|&(_, c)| c == '#').count();
                let end = "#".repeat(hashes);
                for (i, c) in chars.by_ref() {
                    if c == '"' && source[i + 1..].starts_with(&end) {
                        break;
                    }
                }
            }
            '\'' if source[start..].starts_with("'\"'") => {
                chars.nth(1);
            }
            '\'' if source[start..].starts_with(r#"'\"'"#) => {
                chars.nth(2);
            }
            '"' => {
                while let Some((_, c)) = chars.next() {
                    if c == '\\' {
                        chars.next();
                    } else if c == '"' {
                        break;
                    }
                }
            }
            '/' if source[start..].starts_with("//") || source[start..].starts_with("/*") => {
                if source[start..].starts_with("//") {
                    while chars.next_if(|&(_, c)| c != '\n').is_some() {}
                } else {
                    chars.next();
                    let mut depth = 1;
                    while let Some((_, c)) = chars.next() {
                        if c == '/' && chars.next_if(|&(_, d)| d == '*').is_some() {
                            depth += 1;
                        } else if c == '*' && chars.next_if(|&(_, d)| d == '/').is_some() {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                    }
                }
                let end = chars.peek().map_or(source.len(), |&(i, _)| i);
                let text = source[start..end].trim_end();
                let prefix = &source[..start];
                let standalone = prefix.rsplit('\n').next().is_none_or(|p| p.trim().is_empty());
                let tagged = text.starts_with("// SAFETY: ") || text.starts_with("// INVARIANT: ");
                if !standalone || !tagged || text.chars().count() > 120 {
                    found.push((prefix.matches('\n').count() + 1, text.replace('`', "")));
                }
            }
            _ => {}
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::violations;

    #[test]
    fn only_short_standalone_reasons_are_allowed() {
        let code = "// SAFETY: pointer is valid for the call.\n// INVARIANT: ids are unique.\n// prose\n/// docs\n//! inner\nf(); // SAFETY: no\n// SAFETY: \n/* nested /* block */ */";
        assert_eq!(violations("", code), [3, 4, 5, 6, 7, 8]);
        assert_eq!(violations("", &format!("// SAFETY: {}", "x".repeat(110))), [1]);
    }

    #[test]
    fn skips_literals_but_not_following_comments() {
        let source = r###"let c = '"'; let s = "\"//";
let b = br##"a "
// data
/* data */"##; // actual
fn borrow<'a>(x: &'a str) {} // prose"###;
        assert_eq!(violations("", source), [4, 5]);
        assert_eq!(violations("", r#"let c = '\"'; // actual"#), [1]);
        assert_eq!(violations("", r#"let b = b'\"'; /* actual */"#), [1]);
        assert_eq!(violations("", r#"let x = r"// not a comment";"#), []);
        assert_eq!(violations("", r#"let x = r"\u"; // actual"#), [1]);
    }

    #[test]
    fn moved_existing_comments_are_not_new_but_duplicates_are() {
        assert_eq!(violations("// old\n/// Foo", "/// `Foo`\n// old\n// old"), [3]);
    }
}
