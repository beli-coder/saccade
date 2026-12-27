//! Citation linkification: research tool results list sources as
//! `[S1] (kind) Title — Publisher (date) — https://…`. The model cites them as
//! `[S1]`; these helpers collect the id → URL map and rewrite citations into
//! clickable Markdown links, skipping code fences and inline code.

use std::collections::HashMap;

/// Turn `[S1]` citations into clickable Markdown links when a matching source
/// URL was collected from a research tool result. Code fences and inline code
/// are left alone.
pub fn linkify_citations(text: &str, sources: &HashMap<String, String>) -> String {
    if sources.is_empty() || !text.contains("[S") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 64);
    let mut in_fence = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        // Walk the line: skip inline code spans, rewrite [S<n>] citations.
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '`' {
                let mut j = i + 1;
                while j < chars.len() && chars[j] != '`' {
                    j += 1;
                }
                let end = (j + 1).min(chars.len());
                out.extend(&chars[i..end]);
                i = end;
                continue;
            }
            if chars[i] == '[' && i + 2 < chars.len() && chars[i + 1] == 'S' {
                let mut j = i + 2;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                let followed_by_link = j < chars.len() && chars[j] == ']'
                    && j + 1 < chars.len()
                    && chars[j + 1] == '(';
                if j > i + 2 && j < chars.len() && chars[j] == ']' && !followed_by_link {
                    let id: String = chars[i + 1..j].iter().collect();
                    if let Some(url) = sources.get(&id) {
                        // [[S1]](url) — link text is `[S1]`.
                        out.push('[');
                        out.push('[');
                        out.push_str(&id);
                        out.push(']');
                        out.push(']');
                        out.push('(');
                        out.push_str(url);
                        out.push(')');
                        i = j + 1;
                        continue;
                    }
                }
            }
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Collect `[S1] … https://…` source lines from a research tool result so the
/// model's inline citations become clickable links.
pub fn collect_sources(content: &str, sources: &mut HashMap<String, String>) {
    if !content.contains("[S") {
        return;
    }
    for line in content.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix('[') else { continue };
        let Some((id, _)) = rest.split_once(']') else { continue };
        if !id.starts_with('S') || id.len() < 2 || !id[1..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Some(url) = t
            .split_whitespace()
            .find(|w| w.starts_with("http://") || w.starts_with("https://"))
        else {
            continue;
        };
        let url = url.trim_end_matches(&['.', ',', ';', ')'][..]).to_string();
        sources.insert(id.to_string(), url);
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sources() -> HashMap<String, String> {
        let mut m = HashMap::new();
        m.insert("S1".to_string(), "https://example.com/a".to_string());
        m
    }

    #[test]
    fn linkifies_known_citations_and_leaves_unknown_alone() {
        let out = linkify_citations("Energy is conserved [S1]. Also [S2].", &sources());
        assert_eq!(out, "Energy is conserved [[S1]](https://example.com/a). Also [S2].");
    }

    #[test]
    fn does_not_touch_code_or_existing_links() {
        let out = linkify_citations("```\n[S1]\n```\n`[S1]` [S1](https://x)", &sources());
        assert!(out.contains("```\n[S1]\n```"), "{out}");
        assert!(out.contains("`[S1]`"), "{out}");
        assert!(out.contains("[S1](https://x)"), "{out}");
    }

    #[test]
    fn collects_sources_from_research_output() {
        let text = "[S1] (web) Example — https://example.com/a\n[S2] (paper) Other — https://example.com/b.";
        let mut m = HashMap::new();
        collect_sources(text, &mut m);
        assert_eq!(m.len(), 2);
        assert_eq!(m["S2"], "https://example.com/b");
    }
}
