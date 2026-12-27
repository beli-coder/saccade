//! Streaming text assembly for OpenAI-compatible chat completions.
//!
//! Backends differ in how they frame text inside `choices[0].delta`:
//!
//! * most send **incremental tokens** (`"content": " wor"` — append), but
//! * some send **cumulative snapshots** (`"content": "Hello wor"` — the whole
//!   answer so far, which must replace the buffer, not be appended to it).
//!
//! `TextStream` keeps one authoritative buffer per channel (answer text or
//! reasoning text), works out which framing the backend is using, and emits an
//! explicit [`TextUpdate`] so every consumer appends deltas exactly once and
//! replaces snapshots instead of appending them.

/// The framing a backend uses for one text channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// Each frame carries only new text: append it.
    Delta,
    /// Each frame carries the whole text so far: replace with it.
    Snapshot,
}

/// What a consumer should do with one text update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextUpdate {
    /// New text that has not been seen before: append it exactly once.
    Delta(String),
    /// Complete text of the channel so far: replace the buffer with it.
    Snapshot(String),
}

/// Apply a [`TextUpdate`] to a consumer-owned text buffer.
///
/// This is the single place where the delta-vs-snapshot distinction turns into
/// buffer operations, shared by the UI and by tests.
pub fn apply(buf: &mut String, update: TextUpdate) {
    match update {
        TextUpdate::Delta(text) => buf.push_str(&text),
        TextUpdate::Snapshot(text) => {
            buf.clear();
            buf.push_str(&text);
        }
    }
}

/// Accumulator for one text channel of a streaming response.
///
/// The buffer is authoritative: it always holds the complete text received so
/// far. Framing detection is automatic and sticky per channel:
///
/// * the first non-empty frame is emitted as a `Delta` (it is both the first
///   token and the first snapshot);
/// * afterwards a frame that *extends the buffer while starting with the whole
///   buffer* is a cumulative snapshot (a real token would never begin with the
///   entire answer so far);
/// * in snapshot mode, a frame that simply extends the previous snapshot is
///   reduced to the new suffix so downstream work is still incremental, and a
///   frame that rewrites earlier text is emitted as a `Snapshot` (replace).
#[derive(Debug, Default)]
pub struct TextStream {
    buf: String,
    mode: Option<FrameKind>,
}

impl TextStream {
    pub fn new() -> Self {
        Self::default()
    }

    /// Complete text received so far.
    pub fn text(&self) -> &str {
        &self.buf
    }

    /// Framing detected so far (`None` until a second frame decides it).
    pub fn frame_kind(&self) -> Option<FrameKind> {
        self.mode
    }

    /// Feed the next chunk from the backend. Returns what the consumer should
    /// do, or `None` when the chunk adds nothing new.
    pub fn push(&mut self, chunk: &str) -> Option<TextUpdate> {
        if chunk.is_empty() {
            return None;
        }
        match self.mode {
            None => {
                // First text of this channel: emit it once. If the backend is
                // snapshot-framed its next frame will start with this buffer
                // and be recognised as a snapshot below.
                self.mode = Some(FrameKind::Delta);
                self.buf.push_str(chunk);
                Some(TextUpdate::Delta(chunk.to_owned()))
            }
            Some(FrameKind::Delta) => {
                if self.looks_like_snapshot(chunk) {
                    self.mode = Some(FrameKind::Snapshot);
                    self.buf.clear();
                    self.buf.push_str(chunk);
                    Some(TextUpdate::Snapshot(chunk.to_owned()))
                } else {
                    self.buf.push_str(chunk);
                    Some(TextUpdate::Delta(chunk.to_owned()))
                }
            }
            Some(FrameKind::Snapshot) => {
                if chunk == self.buf {
                    // Same snapshot again: nothing new.
                    return None;
                }
                if let Some(suffix) = chunk.strip_prefix(self.buf.as_str()) {
                    let suffix = suffix.to_owned();
                    self.buf.push_str(&suffix);
                    if suffix.is_empty() {
                        None
                    } else {
                        Some(TextUpdate::Delta(suffix))
                    }
                } else {
                    // Earlier text was rewritten (retraction, template change):
                    // the snapshot replaces the buffer.
                    self.buf.clear();
                    self.buf.push_str(chunk);
                    Some(TextUpdate::Snapshot(chunk.to_owned()))
                }
            }
        }
    }

    /// True when `chunk` is the whole buffer so far plus new text, which is
    /// what a cumulative snapshot looks like and a token practically never
    /// does (that would mean a single token beginning with the entire answer).
    fn looks_like_snapshot(&self, chunk: &str) -> bool {
        !self.buf.is_empty() && chunk.len() > self.buf.len() && chunk.starts_with(self.buf.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed chunks and collect the text a consumer would hold via `apply`.
    fn run(chunks: &[&str]) -> (String, Vec<TextUpdate>, TextStream) {
        let mut s = TextStream::new();
        let mut consumer = String::new();
        let mut updates = Vec::new();
        for c in chunks {
            if let Some(u) = s.push(c) {
                apply(&mut consumer, u.clone());
                updates.push(u);
            }
        }
        (consumer, updates, s)
    }

    #[test]
    fn incremental_tokens_are_appended_once() {
        let (text, updates, s) = run(&["Hel", "lo", ",", " world", "!"]);
        assert_eq!(text, "Hello, world!");
        assert_eq!(s.text(), "Hello, world!");
        assert_eq!(s.frame_kind(), Some(FrameKind::Delta));
        assert_eq!(
            updates,
            vec![
                TextUpdate::Delta("Hel".into()),
                TextUpdate::Delta("lo".into()),
                TextUpdate::Delta(",".into()),
                TextUpdate::Delta(" world".into()),
                TextUpdate::Delta("!".into()),
            ]
        );
    }

    #[test]
    fn cumulative_snapshots_replace_instead_of_appending() {
        let (text, updates, s) = run(&["He", "Hello", "Hello world"]);
        // The bug this guards against: "HeHelloHello world".
        assert_eq!(text, "Hello world");
        assert_eq!(s.text(), "Hello world");
        assert_eq!(s.frame_kind(), Some(FrameKind::Snapshot));
        assert_eq!(
            updates,
            vec![
                TextUpdate::Delta("He".into()),
                TextUpdate::Snapshot("Hello".into()),
                TextUpdate::Delta(" world".into()),
            ]
        );
    }

    #[test]
    fn cumulative_snapshots_with_single_character_growth() {
        // A growing word built character by character: "a", "ab", ..., "abc...z"
        let mut acc = String::new();
        let mut expected = String::new();
        let mut updates = Vec::new();
        let mut s = TextStream::new();
        for ch in "abcdefghijklmnopqrstuvwxyz".chars() {
            acc.push(ch);
            expected.push(ch);
            if let Some(u) = s.push(&acc) {
                updates.push(u);
            }
        }
        assert_eq!(s.text(), expected);
        // First frame is emitted as a delta, the second flips to snapshot mode.
        assert_eq!(s.frame_kind(), Some(FrameKind::Snapshot));
        assert_eq!(updates.len(), expected.len());
        let mut consumer = String::new();
        for u in &updates {
            apply(&mut consumer, u.clone());
        }
        assert_eq!(consumer, expected);
    }

    #[test]
    fn snapshot_that_rewrites_earlier_text_replaces_whole_buffer() {
        let mut s = TextStream::new();
        let mut consumer = String::new();
        // The second frame confirms snapshot framing; the third rewrites
        // earlier text, so it must replace the buffer rather than append.
        for c in ["Hello", "Hello world", "Hello brave new world"] {
            if let Some(u) = s.push(c) {
                apply(&mut consumer, u);
            }
        }
        assert_eq!(consumer, "Hello brave new world");
        assert_eq!(s.text(), "Hello brave new world");
        assert_eq!(s.frame_kind(), Some(FrameKind::Snapshot));
    }

    #[test]
    fn snapshot_mode_extension_is_reduced_to_suffix() {
        let mut s = TextStream::new();
        let mut updates = Vec::new();
        for c in ["ab", "abcd", "abcdef", "abcdef"] {
            if let Some(u) = s.push(c) {
                updates.push(u);
            }
        }
        assert_eq!(
            updates,
            vec![
                TextUpdate::Delta("ab".into()),
                TextUpdate::Snapshot("abcd".into()),
                TextUpdate::Delta("ef".into()),
            ]
        );
    }

    #[test]
    fn empty_chunks_are_ignored() {
        let mut s = TextStream::new();
        assert!(s.push("").is_none());
        assert!(s.push("x").is_some());
        assert!(s.push("").is_none());
        assert_eq!(s.text(), "x");
    }

    #[test]
    fn unicode_and_whitespace_are_preserved() {
        let mut s = TextStream::new();
        let mut consumer = String::new();
        for c in ["\n\n", "   ", "héllo", " ", "😀", "\n"] {
            if let Some(u) = s.push(c) {
                apply(&mut consumer, u);
            }
        }
        assert_eq!(consumer, "\n\n   héllo 😀\n");
        assert_eq!(s.text(), "\n\n   héllo 😀\n");
    }

    #[test]
    fn snapshot_suffix_boundary_is_utf8_safe() {
        let mut s = TextStream::new();
        let mut consumer = String::new();
        for c in ["héllo", "héllo wörld", "héllo wörld 😀 é"] {
            if let Some(u) = s.push(c) {
                apply(&mut consumer, u);
            }
        }
        assert_eq!(consumer, "héllo wörld 😀 é");
        assert_eq!(s.text(), consumer);
    }

    #[test]
    fn apply_replaces_on_snapshot_and_appends_on_delta() {
        let mut buf = "Hello".to_string();
        apply(&mut buf, TextUpdate::Delta(" world".into()));
        assert_eq!(buf, "Hello world");
        apply(&mut buf, TextUpdate::Snapshot("Goodbye".into()));
        assert_eq!(buf, "Goodbye");
    }
}
