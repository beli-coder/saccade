//! Pure text and URL helpers for the research tools: URL safety checks for the
//! SSRF guard, dependency-free HTML → text conversion, relevance-based passage
//! selection, and citation formatting.

use std::net::IpAddr;
use std::str::FromStr;

// ---------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    SearchSnippet,
    Abstract,
    FullText,
    DatabaseRecord,
}

impl SourceKind {
    pub fn label(&self) -> &'static str {
        match self {
            SourceKind::SearchSnippet => "snippet",
            SourceKind::Abstract => "abstract",
            SourceKind::FullText => "full text",
            SourceKind::DatabaseRecord => "database record",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    /// Stable citation id such as `S1`.
    pub id: String,
    pub kind: SourceKind,
    pub title: String,
    pub url: String,
    pub publisher: Option<String>,
    pub date: Option<String>,
    pub evidence: Option<String>,
}

/// One block per source, e.g.
/// `[S1] (abstract) Title — Publisher (2024-05-02) — https://example.org/x`
/// followed by an `excerpt: ...` line when evidence text is present.
pub fn format_sources(sources: &[Source]) -> String {
    let mut out = String::new();
    for s in sources {
        out.push('[');
        out.push_str(&s.id);
        out.push_str("] (");
        out.push_str(s.kind.label());
        out.push_str(") ");
        out.push_str(&normalize_whitespace(&s.title));
        let mut tail = String::new();
        if let Some(p) = s.publisher.as_deref().map(normalize_whitespace).filter(|p| !p.is_empty()) {
            tail.push_str(" — ");
            tail.push_str(&p);
        }
        if let Some(d) = s.date.as_deref().map(normalize_whitespace).filter(|d| !d.is_empty()) {
            tail.push_str(&format!(" ({d})"));
        }
        if !tail.is_empty() {
            out.push_str(&tail);
        }
        out.push_str(" — ");
        out.push_str(&s.url);
        if let Some(ev) = s.evidence.as_deref() {
            let one = normalize_whitespace(ev);
            if !one.is_empty() {
                out.push_str("\nexcerpt: ");
                out.push_str(&clip_chars(&one, 400));
            }
        }
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------
// Basic string helpers
// ---------------------------------------------------------------------------

/// Collapse every whitespace run to a single space and trim.
pub fn normalize_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Char-safe truncation. Adds `...` when the text is longer than `max` (and
/// `max >= 3`), so the result is at most `max` chars.
pub fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max < 3 {
        return s.chars().take(max).collect();
    }
    let mut out: String = s.chars().take(max - 3).collect();
    out.push_str("...");
    out
}

// ---------------------------------------------------------------------------
// URL safety (SSRF guard for read_webpage)
// ---------------------------------------------------------------------------

/// True only for globally routable unicast addresses.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let blocked = v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || o[0] == 0
                || (o[0] == 100 && (64..=127).contains(&o[1])) // CGNAT 100.64/10
                || o[0] >= 240;
            !blocked
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            let blocked = v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (first & 0xfe00) == 0xfc00 // unique local fc00::/7
                || v6.is_unicast_link_local();
            !blocked
        }
    }
}

fn is_blocked_hostname(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return true;
    }
    if h == "localhost"
        || h == "metadata"
        || h == "metadata.google.internal"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h.ends_with(".lan")
        || h.ends_with(".home.arpa")
        || h.ends_with(".localdomain")
        || h.ends_with(".intranet")
        || h.ends_with(".in-addr.arpa")
    {
        return true;
    }
    false
}

/// Lowercased host of an http(s) URL, without brackets or port.
pub fn host_of(url: &str) -> Option<String> {
    let lower = url.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("http://").or_else(|| lower.strip_prefix("https://"))?;
    let authority = rest.split(['/', '#', '?']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    // Userinfo is invalid for our purposes; host is after the last '@'.
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(port) = host_port.strip_prefix('[') {
        let h = port.split(']').next().unwrap_or("");
        return if h.is_empty() { None } else { Some(h.to_string()) };
    }
    let host = host_port.split(':').next().unwrap_or("");
    if host.is_empty() { None } else { Some(host.to_string()) }
}

/// `Some(reason)` when a URL must not be fetched by the general webpage reader.
pub fn url_safety_error(url: &str) -> Option<String> {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("https://") {
        r
    } else {
        return Some("only http:// and https:// URLs can be fetched".into());
    };
    let authority = rest.split(['/', '#', '?']).next().unwrap_or("");
    if authority.is_empty() {
        return Some("URL has no host".into());
    }
    if authority.contains('@') {
        return Some("URLs containing userinfo (user:pass@host) are not fetched".into());
    }
    let host = match host_of(u) {
        Some(h) => h,
        None => return Some("URL has no host".into()),
    };
    if let Ok(ip) = IpAddr::from_str(&host) {
        if !is_public_ip(ip) {
            return Some(format!("address {ip} is private, loopback or otherwise non-public"));
        }
        return None;
    }
    if is_blocked_hostname(&host) {
        return Some(format!("host {host} is local or internal and is not fetched"));
    }
    None
}

// ---------------------------------------------------------------------------
// HTML → text
// ---------------------------------------------------------------------------

const MAX_OUT_CHARS: usize = 200_000;

fn find_ci(hay: &str, needle: &str, from: usize) -> Option<usize> {
    let hb = hay.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || hb.len() < nb.len() {
        return None;
    }
    let lower: Vec<u8> = hb
        .iter()
        .map(|b| if b.is_ascii_uppercase() { b + 32 } else { *b })
        .collect();
    let n0 = nb[0] | 0x20;
    let mut i = from;
    while i + nb.len() <= hb.len() {
        if lower[i] == n0 && lower[i..i + nb.len()] == *nb {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn decode_entity(ent: &str) -> Option<char> {
    if let Some(num) = ent.strip_prefix('#') {
        let (digits, radix) = if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
            (hex, 16)
        } else {
            (num, 10)
        };
        return u32::from_str_radix(digits, radix)
            .ok()
            .and_then(char::from_u32)
            .or(Some('\u{fffd}'));
    }
    Some(match ent {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" | "#39" => '\'',
        "nbsp" => ' ',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "copy" => '©',
        "times" => '×',
        "divide" => '÷',
        "plusmn" => '±',
        "deg" => '°',
        "micro" => 'µ',
        "alpha" => 'α',
        "beta" => 'β',
        "gamma" => 'γ',
        "delta" => 'δ',
        "Delta" => 'Δ',
        "theta" => 'θ',
        "lambda" => 'λ',
        "mu" => 'μ',
        "pi" => 'π',
        "sigma" => 'σ',
        "phi" => 'φ',
        "omega" => 'ω',
        "Omega" => 'Ω',
        "rarr" => '→',
        "larr" => '←',
        "le" => '≤',
        "ge" => '≥',
        "ne" => '≠',
        "infin" => '∞',
        "sum" => '∑',
        _ => return None,
    })
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        match after.find(';') {
            Some(end) if end > 1 && end <= 12 && after[1..end].chars().all(|c| c.is_ascii_alphanumeric() || c == '#') => {
                let ent = &after[1..end];
                match decode_entity(ent) {
                    Some(ch) => out.push(ch),
                    None => out.push_str(&after[..=end]),
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Elements whose whole subtree is dropped (navigation chrome and scripts).
const DROP_BLOCKS: [&str; 13] = [
    "script", "style", "noscript", "svg", "template", "iframe", "nav", "header", "footer", "aside",
    "form", "button", "select",
];

/// Tags that force a paragraph break when they close.
const BLOCK_ENDS: [&str; 12] = [
    "p", "div", "section", "article", "tr", "table", "blockquote", "pre", "ul", "ol", "main",
    "dialog",
];

fn find_tag_end(b: &[u8], from: usize) -> Option<usize> {
    // End of a tag, respecting quoted attribute values.
    let mut i = from;
    let mut quote: Option<u8> = None;
    while i < b.len() {
        let c = b[i];
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == b'"' || c == b'\'' {
                    quote = Some(c);
                } else if c == b'>' {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Convert an HTML document into readable, bounded plain text.
pub fn html_to_text(html: &str) -> String {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let mut i = 0usize;
    let mut pre_depth = 0usize;
    let mut pending_heading: Option<usize> = None;
    let mut in_code_inline = false;
    let mut table_row_cells = 0usize;

    while i < len && out.chars().count() < MAX_OUT_CHARS {
        if bytes[i] != b'<' {
            let next = match html[i..].find('<') {
                Some(p) => i + p,
                None => len,
            };
            let raw = &html[i..next];
            let text = decode_entities(raw);
            if let Some(level) = pending_heading.take() {
                if !text.trim().is_empty() {
                    push_break(&mut out);
                    for _ in 0..level {
                        out.push('#');
                    }
                    out.push(' ');
                    out.push_str(&normalize_whitespace(&text));
                    i = next;
                    continue;
                }
                pending_heading = Some(level);
            }
            if pre_depth > 0 {
                out.push_str(&text);
            } else if in_code_inline {
                out.push_str(&text);
            } else {
                let collapsed = normalize_whitespace(&text);
                if !collapsed.is_empty() {
                    let need_space = out
                        .chars()
                        .last()
                        .map(|c| !c.is_whitespace() && c != '\n')
                        .unwrap_or(false);
                    if need_space {
                        out.push(' ');
                    }
                    out.push_str(&collapsed);
                } else if !out.is_empty() && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
            }
            i = next;
            continue;
        }

        // Comments, doctype, processing instructions.
        if html[i..].starts_with("<!--") {
            i = find_ci(html, "-->", i + 4).map(|p| p + 3).unwrap_or(len);
            continue;
        }
        if html[i..].starts_with("<!") || html[i..].starts_with("<?") {
            i = find_tag_end(bytes, i + 2).map(|p| p + 1).unwrap_or(len);
            continue;
        }

        let Some(close) = find_tag_end(bytes, i + 1) else {
            // Stray '<' with no closing '>': treat as text.
            out.push('<');
            i += 1;
            continue;
        };
        let interior = html[i + 1..close].trim();
        i = close + 1;
        if interior.is_empty() {
            continue;
        }
        let closing = interior.starts_with('/');
        let body = interior.trim_start_matches('/').trim_start();
        let name_end = body
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(body.len());
        let name = body[..name_end].to_ascii_lowercase();
        let self_closing = interior.ends_with('/');

        // Dropped blocks: skip their entire subtree.
        if !closing && !self_closing && DROP_BLOCKS.contains(&name.as_str()) {
            let open_needle = format!("<{name}");
            let close_needle = format!("</{name}");
            let mut depth = 1usize;
            let mut scan = i;
            let mut end_at: Option<usize> = None;
            while depth > 0 {
                let next_close = find_ci(html, &close_needle, scan);
                let next_open = find_ci(html, &open_needle, scan);
                match (next_open, next_close) {
                    (Some(o), Some(c)) if o < c => {
                        let after = html.as_bytes().get(o + open_needle.len()).copied().unwrap_or(b' ');
                        if after == b'>' || after.is_ascii_whitespace() || after == b'/' {
                            depth += 1;
                            scan = o + open_needle.len();
                        } else {
                            scan = o + 1;
                        }
                    }
                    (_, Some(c)) => {
                        depth -= 1;
                        if depth == 0 {
                            let after = bytes.get(c + close_needle.len()).copied().unwrap_or(b'>');
                            let tag_end = find_tag_end(bytes, c).map(|p| p + 1).unwrap_or(len);
                            end_at = Some(if after == b'>' { tag_end } else { c + close_needle.len() });
                        } else {
                            scan = c + close_needle.len();
                        }
                    }
                    (Some(_), None) => break,
                    (None, None) => {
                        // Unclosed dropped block: skip to end of document.
                        end_at = Some(len);
                        break;
                    }
                }
            }
            if end_at.is_none() {
                // Missing closing tag: skip to end.
                end_at = Some(len);
            }
            if let Some(e) = end_at {
                i = e;
            }
            continue;
        }

        match (closing, name.as_str()) {
            (false, "h1") | (false, "h2") | (false, "h3") | (false, "h4") | (false, "h5")
            | (false, "h6") => {
                pending_heading = Some(name[1..].parse::<usize>().unwrap_or(1));
            }
            (true, "h1") | (true, "h2") | (true, "h3") | (true, "h4") | (true, "h5")
            | (true, "h6") => {
                pending_heading = None;
                push_break(&mut out);
            }
            (false, "pre") => {
                pre_depth += 1;
                if !out.is_empty() {
                    push_break(&mut out);
                }
                out.push_str("```\n");
            }
            (true, "pre") => {
                pre_depth = pre_depth.saturating_sub(1);
                let trimmed = out.trim_end().to_string();
                out = trimmed;
                out.push_str("\n```\n\n");
            }
            (false, "code") if pre_depth == 0 => {
                in_code_inline = true;
                out.push('`');
            }
            (true, "code") if pre_depth == 0 => {
                in_code_inline = false;
                out.push('`');
            }
            (false, "li") => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("- ");
            }
            (true, "li") => push_break(&mut out),
            (false, "br") => out.push('\n'),
            (false, "td") | (false, "th") => {
                if table_row_cells > 0 {
                    out.push_str(" | ");
                }
                table_row_cells += 1;
            }
            (true, "td") | (true, "th") => {}
            (true, "tr") => {
                table_row_cells = 0;
                push_break(&mut out);
            }
            (false, "math") => {
                out.push('$');
            }
            (true, "math") => {
                out.push('$');
            }
            (true, t) if BLOCK_ENDS.contains(&t) => push_break(&mut out),
            (true, t) if t.starts_with("h") && t.len() == 2 => push_break(&mut out),
            _ => {}
        }

    }

    // Tidy: strip trailing spaces per line, collapse 3+ newlines.
    let mut tidied = String::with_capacity(out.len());
    let mut blank_run = 0usize;
    for line in out.lines() {
        let l = line.trim_end();
        if l.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 {
                tidied.push('\n');
            }
            continue;
        }
        blank_run = 0;
        tidied.push_str(l);
        tidied.push('\n');
    }
    let trimmed = tidied.trim();
    clip_chars(trimmed, MAX_OUT_CHARS)
}

fn push_break(out: &mut String) {
    while out.ends_with(' ') || out.ends_with('\t') {
        out.pop();
    }
    if out.is_empty() {
        return;
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.ends_with("\n\n") {
        out.push('\n');
    }
}

// ---------------------------------------------------------------------------
// Passage selection
// ---------------------------------------------------------------------------

const STOP_WORDS: [&str; 44] = [
    "the", "and", "for", "with", "that", "this", "from", "are", "was", "were", "have", "has", "had",
    "not", "but", "you", "your", "can", "will", "into", "about", "what", "which", "how", "why",
    "when", "where", "who", "its", "their", "they", "them", "then", "than", "also", "such", "more",
    "most", "some", "any", "all", "each", "other", "only",
];

fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in query.chars() {
        if ch.is_alphanumeric() {
            cur.extend(ch.to_lowercase());
        } else if !cur.is_empty() {
            if cur.chars().count() >= 2 && !STOP_WORDS.contains(&cur.as_str()) && !terms.contains(&cur) {
                terms.push(std::mem::take(&mut cur));
            }
            cur.clear();
        }
    }
    if cur.chars().count() >= 2 && !STOP_WORDS.contains(&cur.as_str()) && !terms.contains(&cur) {
        terms.push(cur);
    }
    terms
}

fn count_occurrences(hay: &str, term: &str) -> usize {
    if term.is_empty() {
        return 0;
    }
    hay.matches(term).count()
}

/// Pick the paragraphs that best match `query`, in document order, under a
/// character budget.
pub fn extract_passages(text: &str, query: &str, max_chars: usize) -> String {
    if text.trim().is_empty() || max_chars == 0 {
        return String::new();
    }
    let paragraphs: Vec<&str> = text
        .split('\n')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if paragraphs.is_empty() {
        return String::new();
    }
    let terms = query_terms(query);
    if terms.is_empty() {
        let mut out = String::new();
        for p in paragraphs {
            if out.chars().count() + p.chars().count() + 2 > max_chars {
                break;
            }
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(p);
        }
        return out;
    }

    let lower_paras: Vec<String> = paragraphs.iter().map(|p| p.to_lowercase()).collect();
    let mut scored: Vec<(usize, f64)> = Vec::new();
    for (idx, p) in paragraphs.iter().enumerate() {
        if p.chars().count() < 40 {
            continue;
        }
        let lp = &lower_paras[idx];
        let mut score = 0.0f64;
        for t in &terms {
            let c = count_occurrences(lp, t);
            if c > 0 {
                score += c as f64;
            }
        }
        // Bonus for early appearance in the paragraph (often the topic sentence).
        let head_len = (lp.chars().count() / 4).max(1);
        let head: String = lp.chars().take(head_len).collect();
        for t in &terms {
            if head.contains(t.as_str()) {
                score += 2.0;
            }
        }
        if score > 0.0 {
            scored.push((idx, score));
        }
    }
    // Always consider the opening paragraph.
    if paragraphs[0].chars().count() >= 40 && !scored.iter().any(|(i, _)| *i == 0) {
        scored.push((0, 0.1));
    }
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0)));

    let mut chosen: Vec<usize> = Vec::new();
    let mut used = 0usize;
    for (idx, _) in scored {
        let plen = paragraphs[idx].chars().count();
        let extra = if chosen.is_empty() { 0 } else { 2 };
        if used + plen + extra <= max_chars {
            chosen.push(idx);
            used += plen + extra;
        } else if chosen.is_empty() {
            // Nothing fits whole: truncate the single best paragraph.
            return clip_chars(paragraphs[idx], max_chars);
        }
    }
    chosen.sort_unstable();
    let mut out = String::new();
    for idx in chosen {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(paragraphs[idx]);
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_http_schemes() {
        assert!(url_safety_error("file:///etc/passwd").is_some());
        assert!(url_safety_error("javascript:alert(1)").is_some());
        assert!(url_safety_error("data:text/html,hi").is_some());
        assert!(url_safety_error("ftp://example.com/x").is_some());
        assert!(url_safety_error("mailto:a@b.c").is_some());
    }

    #[test]
    fn rejects_loopback_and_private_literals() {
        for u in [
            "http://127.0.0.1/",
            "http://127.8.9.10:8080/x",
            "http://10.0.0.5/",
            "http://172.16.3.4/",
            "http://172.31.255.255/",
            "http://192.168.1.1/admin",
            "http://169.254.169.254/latest/meta-data",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            "http://224.0.0.1/",
            "http://[::1]/",
            "http://[fe80::1]/",
            "http://[fd00::1]/",
            "http://[::ffff:127.0.0.1]/",
        ] {
            assert!(url_safety_error(u).is_some(), "expected rejection: {u}");
        }
    }

    #[test]
    fn rejects_local_hostnames_and_userinfo() {
        for u in [
            "http://localhost/x",
            "http://LOCALHOST./x",
            "http://app.localhost/",
            "http://printer.local/",
            "http://db.internal/",
            "http://router.lan/",
            "http://metadata.google.internal/",
            "http://user:pass@example.com/",
            "http:///nohost",
        ] {
            assert!(url_safety_error(u).is_some(), "expected rejection: {u}");
        }
    }

    #[test]
    fn accepts_public_urls() {
        assert_eq!(url_safety_error("https://en.wikipedia.org/wiki/Rust_(programming_language)"), None);
        assert_eq!(url_safety_error("http://example.com:8080/a?b=c"), None);
        assert_eq!(url_safety_error("https://8.8.8.8/"), None);
        assert_eq!(url_safety_error("  https://1.1.1.1/  "), None);
    }

    #[test]
    fn host_of_strips_scheme_port_and_brackets() {
        assert_eq!(host_of("https://Example.COM:443/x"), Some("example.com".into()));
        assert_eq!(host_of("http://[2001:db8::1]:8080/"), Some("2001:db8::1".into()));
        assert_eq!(host_of("ftp://example.com"), None);
        assert_eq!(host_of("http:///x"), None);
    }

    #[test]
    fn public_ip_classification() {
        assert!(is_public_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_public_ip("10.1.2.3".parse().unwrap()));
        assert!(!is_public_ip("::1".parse().unwrap()));
        assert!(!is_public_ip("::ffff:192.168.0.1".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn html_drops_script_style_and_chrome() {
        let html = "<html><head><style>p{color:red}</style><script>alert('x')</script></head><body><nav>Home</nav><p>Hello&nbsp;world</p><footer>foot</footer></body></html>";
        let t = html_to_text(html);
        assert!(!t.contains("color"), "{t}");
        assert!(!t.contains("alert"), "{t}");
        assert!(!t.contains("Home"), "{t}");
        assert!(!t.contains("foot"), "{t}");
        assert!(t.contains("Hello world"), "{t}");
    }

    #[test]
    fn html_renders_headings_lists_and_code() {
        let html = "<h2>Section</h2><p>Intro text</p><ul><li>one</li><li>two</li></ul><pre>fn main() {\n  x();\n}</pre><p>Use <code>cargo</code> to build.</p>";
        let t = html_to_text(html);
        assert!(t.contains("## Section"), "{t}");
        assert!(t.contains("- one"), "{t}");
        assert!(t.contains("- two"), "{t}");
        assert!(t.contains("```"), "{t}");
        assert!(t.contains("x();"), "{t}");
        assert!(t.contains("`cargo`"), "{t}");
    }

    #[test]
    fn html_tables_and_entities() {
        let html = "<table><tr><th>Name</th><th>Value</th></tr><tr><td>a &amp; b</td><td>&#73;&#x20ac;</td></tr></table><p>3 &times; 4 = 12</p>";
        let t = html_to_text(html);
        assert!(t.contains("Name | Value"), "{t}");
        assert!(t.contains("a & b | I€"), "{t}");
        assert!(t.contains("3 × 4"), "{t}");
    }

    #[test]
    fn html_math_tex_kept() {
        let html = "<p>Energy <math><annotation encoding=\"application/x-tex\">E=mc^2</annotation></math> here</p>";
        let t = html_to_text(html);
        assert!(t.contains("E=mc^2"), "{t}");
    }

    #[test]
    fn html_never_panics_on_malformed_input() {
        for html in [
            "<p>unclosed",
            "<script>never closed",
            "<<<>>> <a href=\"unterminated>text",
            "<div><p>a</div></p></span>",
            "<h1>",
            "</",
            "&#; &#x; &#xZZ; &unknown;",
            "<td>cell",
            "<pre>never closed",
        ] {
            let _ = html_to_text(html);
        }
    }

    #[test]
    fn passages_pick_relevant_paragraphs_in_order() {
        let text = "Intro paragraph with general information about many unrelated things.\n\nFerrous metals contain iron and show ferromagnetism below the Curie temperature.\n\nUnrelated filler about gardening and seasonal flowers in spring.\n\nThe Curie temperature of iron is about 1043 K, above which ferromagnetism disappears.";
        let got = extract_passages(text, "iron curie temperature ferromagnetism", 400);
        assert!(got.contains("Ferrous metals"), "{got}");
        assert!(got.contains("1043 K"), "{got}");
        assert!(!got.contains("gardening"), "{got}");
        let pos1 = got.find("Ferrous").unwrap();
        let pos2 = got.find("1043 K").unwrap();
        assert!(pos1 < pos2, "document order preserved");
    }

    #[test]
    fn passages_respect_budget_and_empty_cases() {
        let text = "A fairly long paragraph about physics and energy and momentum conservation laws.\n\nAnother long paragraph about energy in thermodynamics and work.";
        let got = extract_passages(text, "energy", 60);
        assert!(got.chars().count() <= 60, "{} chars", got.chars().count());
        assert_eq!(extract_passages("", "q", 100), "");
        assert_eq!(extract_passages("abc", "q", 0), "");
        let plain = extract_passages("First paragraph.\n\nSecond paragraph.", "", 100);
        assert!(plain.starts_with("First paragraph."));
    }

    #[test]
    fn sources_are_formatted_with_kind_and_excerpt() {
        let s = vec![Source {
            id: "S1".into(),
            kind: SourceKind::Abstract,
            title: "A  study\nof things".into(),
            url: "https://example.org/x".into(),
            publisher: Some("Journal of Tests".into()),
            date: Some("2024-05-02".into()),
            evidence: Some("line one\nline two".into()),
        }];
        let out = format_sources(&s);
        assert!(out.starts_with("[S1] (abstract) A study of things — Journal of Tests (2024-05-02) — https://example.org/x"), "{out}");
        assert!(out.contains("excerpt: line one line two"), "{out}");
        let long = "x".repeat(500);
        let s2 = vec![Source {
            id: "S2".into(),
            kind: SourceKind::FullText,
            title: "T".into(),
            url: "https://example.org".into(),
            publisher: None,
            date: None,
            evidence: Some(long),
        }];
        let out2 = format_sources(&s2);
        assert!(out2.contains("..."), "long excerpt truncated");
        assert!(out2.chars().count() < 520);
    }

    #[test]
    fn clip_and_normalize() {
        assert_eq!(clip_chars("hello", 10), "hello");
        assert_eq!(clip_chars("hello world", 8), "hello...");
        assert_eq!(clip_chars("hello", 2), "he");
        assert_eq!(clip_chars("héllo wörld", 8).chars().count(), 8);
        assert_eq!(normalize_whitespace("  a\n\t b   c "), "a b c");
    }
}
