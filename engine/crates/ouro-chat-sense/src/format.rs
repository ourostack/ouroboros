//! Mobile-safe text: phones render wide Markdown tables and deep headings badly.

/// Rewrites Markdown tables as `- a: b` bullet rows, flattens headings to bold lines,
/// and collapses runs of blank lines. Fenced code is left untouched.
pub fn mobile_format(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut header: Option<Vec<String>> = None;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            header = None;
            out.push(line.trim_end().to_string());
            continue;
        }
        if in_fence {
            out.push(line.trim_end().to_string());
            continue;
        }
        if is_table_row(t) {
            let cells = cells(t);
            if cells.iter().all(|c| is_divider(c)) {
                continue;
            }
            match &header {
                None => header = Some(cells),
                Some(h) => {
                    let row = h
                        .iter()
                        .zip(&cells)
                        .map(|(k, v)| format!("{k}: {v}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.push(format!("- {row}"));
                }
            }
            continue;
        }
        header = None;
        if let Some(h) = t.strip_prefix('#') {
            let title = h.trim_start_matches('#').trim();
            out.push(format!("**{title}**"));
        } else {
            out.push(line.trim_end().to_string());
        }
    }
    let mut collapsed: Vec<String> = Vec::new();
    for l in out {
        if l.is_empty() && collapsed.last().is_some_and(String::is_empty) {
            continue;
        }
        collapsed.push(l);
    }
    collapsed.join("\n").trim().to_string()
}

fn is_table_row(t: &str) -> bool {
    t.starts_with('|') && t.ends_with('|') && t.len() > 2
}

fn cells(t: &str) -> Vec<String> {
    t.trim_matches('|')
        .split('|')
        .map(|c| c.trim().to_string())
        .collect()
}

fn is_divider(c: &str) -> bool {
    !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' '))
}
