//! Server-sent events framing, shared by each wire format's stream parser.
//!
//! [`SseFramer`] turns network chunks into events, as the SSE spec frames
//! them, without knowing what the events mean:
//! - Lines may end in `\n`, `\r\n` or `\r`, split across chunks anywhere.
//! - A leading byte-order mark is ignored; `data:` lines are joined by `\n`;
//!   a blank line ends an event; `id:`, `retry:` and comments are skipped.
//! - A line or event over [`MAX_EVENT_BYTES`] is dropped and reported as
//!   [`Frame::Skipped`], so a hostile stream can't grow memory.
//! - An event named (`event: <name>`) as irrelevant by the parser's filter
//!   is dropped quietly: its data is not kept and no JSON is parsed; so is an
//!   oversized line inside it, once the name has been read.

/// Longest line or event kept in memory; longer ones are skipped and
/// reported. Usage events are a few hundred bytes, so this is generous.
pub(crate) const MAX_EVENT_BYTES: usize = 64 * 1024;

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// One event, as handed to the parser.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame<'a> {
    /// The event's `data:` payload (never empty).
    Data(&'a [u8]),
    /// An event or line was too large and was dropped: something may be
    /// missing.
    Skipped,
}

/// Incremental SSE framing: [`feed`](Self::feed) every chunk, then
/// [`finish`](Self::finish) once.
#[derive(Debug)]
pub(crate) struct SseFramer {
    /// Events whose names are listed here are kept; others are dropped.
    /// `None` keeps every event (named or not).
    relevant: Option<&'static [&'static [u8]]>,
    /// Maximum byte length of a single line or event before it is skipped.
    max_event_bytes: usize,
    /// Bytes of the current, unfinished line.
    line: Vec<u8>,
    /// The current line grew past [`MAX_EVENT_BYTES`]; drop it.
    skipping_line: bool,
    /// The previous chunk ended in `\r`; a leading `\n` belongs to it.
    after_cr: bool,
    seen_first_line: bool,
    /// `data:` payload of the current event (multi-line data joined by `\n`).
    data: Vec<u8>,
    /// The current event is too large; drop it and report it once.
    skipping_event: bool,
    /// The current event is named as irrelevant; drop it quietly.
    ignoring_event: bool,
}

impl SseFramer {
    /// A framer keeping only the events named in `relevant`, plus unnamed
    /// ones; `None` keeps every event.
    pub(crate) fn new(relevant: Option<&'static [&'static [u8]]>) -> Self {
        Self {
            relevant,
            max_event_bytes: MAX_EVENT_BYTES,
            line: Vec::new(),
            skipping_line: false,
            after_cr: false,
            seen_first_line: false,
            data: Vec::new(),
            skipping_event: false,
            ignoring_event: false,
        }
    }

    /// Like [`Self::new`], with a custom maximum byte cap per line/event
    /// (used by MCP Streamable HTTP, where a single JSON-RPC event can be
    /// up to the response body limit).
    #[cfg(feature = "mcp")]
    pub(crate) fn with_max_event_bytes(
        relevant: Option<&'static [&'static [u8]]>,
        max_event_bytes: usize,
    ) -> Self {
        Self {
            max_event_bytes,
            ..Self::new(relevant)
        }
    }

    /// Feeds the next network chunk, calling `on_frame` for every event it
    /// completes.
    pub(crate) fn feed(&mut self, chunk: &[u8], mut on_frame: impl FnMut(Frame<'_>)) {
        let mut rest = chunk;
        if self.after_cr && !rest.is_empty() {
            self.after_cr = false;
            if rest[0] == b'\n' {
                rest = &rest[1..];
            }
        }
        while let Some(end) = rest.iter().position(|&b| b == b'\n' || b == b'\r') {
            self.buffer_line_bytes(&rest[..end]);
            self.finish_line(&mut on_frame);
            let terminator_len = match (rest[end], rest.get(end + 1)) {
                (b'\r', Some(b'\n')) => 2,
                (b'\r', None) => {
                    self.after_cr = true;
                    1
                }
                _ => 1,
            };
            rest = &rest[end + terminator_len..];
        }
        self.buffer_line_bytes(rest);
    }

    /// Ends the stream. An unterminated last line or event is still
    /// dispatched, since upstream may close without a blank line.
    pub(crate) fn finish(&mut self, mut on_frame: impl FnMut(Frame<'_>)) {
        if !self.line.is_empty() || self.skipping_line {
            self.finish_line(&mut on_frame);
        }
        self.dispatch_event(&mut on_frame);
    }

    fn buffer_line_bytes(&mut self, bytes: &[u8]) {
        if self.skipping_line {
            return;
        }
        if self.line.len().saturating_add(bytes.len()) > self.max_event_bytes {
            self.line.clear();
            self.skipping_line = true;
            return;
        }
        self.line.extend_from_slice(bytes);
    }

    fn finish_line(&mut self, on_frame: &mut impl FnMut(Frame<'_>)) {
        if std::mem::take(&mut self.skipping_line) {
            // The dropped line may have held something that mattered, unless
            // its event is already named irrelevant: then nothing is missing.
            // Order matters. A line that grew past the cap before the `event:`
            // line named its event was reported (`skip_event` ran, and
            // `dispatch_event` reports a skipped event first): the name came
            // too late to know the line didn't matter.
            if !self.ignoring_event {
                self.skip_event();
            }
            return;
        }
        // Take the buffer to read it while updating `self`, then hand it back
        // so its capacity is reused for the next line.
        let mut line = std::mem::take(&mut self.line);
        self.process_line(&line, on_frame);
        line.clear();
        self.line = line;
    }

    fn process_line(&mut self, line: &[u8], on_frame: &mut impl FnMut(Frame<'_>)) {
        let line = if std::mem::replace(&mut self.seen_first_line, true) {
            line
        } else {
            line.strip_prefix(UTF8_BOM).unwrap_or(line)
        };
        if line.is_empty() {
            self.dispatch_event(on_frame);
        } else if let Some(value) = line.strip_prefix(b"data:") {
            self.append_data(strip_leading_space(value));
        } else if let Some(name) = line.strip_prefix(b"event:")
            && self
                .relevant
                .is_some_and(|relevant| !relevant.contains(&strip_leading_space(name)))
        {
            self.ignoring_event = true;
            self.data.clear();
        }
        // `id:`, `retry:` and comments are not needed.
    }

    fn append_data(&mut self, value: &[u8]) {
        if self.skipping_event || self.ignoring_event {
            return;
        }
        if self
            .data
            .len()
            .saturating_add(value.len())
            .saturating_add(1)
            > self.max_event_bytes
        {
            self.skip_event();
            return;
        }
        if !self.data.is_empty() {
            self.data.push(b'\n');
        }
        self.data.extend_from_slice(value);
    }

    /// Drops the current event; it is reported once, when it ends.
    fn skip_event(&mut self) {
        self.data.clear();
        self.skipping_event = true;
    }

    fn dispatch_event(&mut self, on_frame: &mut impl FnMut(Frame<'_>)) {
        let skipped = std::mem::take(&mut self.skipping_event);
        let ignored = std::mem::take(&mut self.ignoring_event);
        if skipped {
            on_frame(Frame::Skipped);
        } else if !ignored && !self.data.is_empty() {
            on_frame(Frame::Data(&self.data));
        }
        self.data.clear();
    }
}

fn strip_leading_space(value: &[u8]) -> &[u8] {
    value.strip_prefix(b" ").unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every frame of `chunks`, as owned data (`None` for a skipped one).
    fn frames(
        relevant: Option<&'static [&'static [u8]]>,
        chunks: &[&[u8]],
    ) -> Vec<Option<Vec<u8>>> {
        let mut framer = SseFramer::new(relevant);
        let mut out = Vec::new();
        let mut collect = |frame: Frame<'_>| {
            out.push(match frame {
                Frame::Data(data) => Some(data.to_vec()),
                Frame::Skipped => None,
            });
        };
        for chunk in chunks {
            framer.feed(chunk, &mut collect);
        }
        framer.finish(&mut collect);
        out
    }

    #[test]
    fn events_are_framed_under_every_line_ending_and_split() {
        // Arrange
        let stream = ": comment\nid: 1\ndata: a\ndata: b\n\ndata:c\n\n";
        let expected = vec![Some(b"a\nb".to_vec()), Some(b"c".to_vec())];

        for ending in ["\n", "\r\n", "\r"] {
            let text = stream.replace('\n', ending);
            let bytes = text.as_bytes();
            for split in 0..=bytes.len() {
                // Act
                let got = frames(None, &[&bytes[..split], &bytes[split..]]);

                // Assert
                assert_eq!(got, expected, "{ending:?} split at {split}");
            }
        }
    }

    #[test]
    fn a_leading_bom_and_an_unterminated_last_event_are_handled() {
        // Act
        let got = frames(None, &["\u{feff}data: x".as_bytes()]);

        // Assert
        assert_eq!(got, vec![Some(b"x".to_vec())]);
    }

    #[test]
    fn events_named_as_irrelevant_are_dropped_and_others_kept() {
        // Arrange
        const RELEVANT: &[&[u8]] = &[b"keep"];
        let stream = b"event: drop\ndata: 1\n\nevent: keep\ndata: 2\n\ndata: 3\n\n";

        // Act + Assert
        assert_eq!(
            frames(Some(RELEVANT), &[stream]),
            vec![Some(b"2".to_vec()), Some(b"3".to_vec())]
        );
        assert_eq!(frames(None, &[stream]).len(), 3);
    }

    #[test]
    fn an_oversized_line_or_event_is_reported_once_as_skipped() {
        // Arrange
        let long_line = format!("data: {}\n\ndata: ok\n\n", "x".repeat(MAX_EVENT_BYTES));
        let line = format!("data: {}\n", "x".repeat(1000));
        let long_event = line.repeat(MAX_EVENT_BYTES / 1000 + 1) + "\ndata: ok\n\n";

        for stream in [long_line, long_event] {
            // Act
            let got = frames(None, &[stream.as_bytes()]);

            // Assert
            assert_eq!(got, vec![None, Some(b"ok".to_vec())]);
        }
    }

    /// `stream` as one chunk, then in chunks of each of several sizes, so the
    /// oversized line is also seen split across many chunks.
    fn frames_under_each_chunking(
        relevant: Option<&'static [&'static [u8]]>,
        stream: &str,
    ) -> Vec<Vec<Option<Vec<u8>>>> {
        let bytes = stream.as_bytes();
        [bytes.len(), 1024, 7, 1]
            .into_iter()
            .map(|size| frames(relevant, &bytes.chunks(size).collect::<Vec<_>>()))
            .collect()
    }

    const KEEP: &[&[u8]] = &[b"keep"];

    #[test]
    fn an_oversized_line_in_an_event_named_as_irrelevant_is_dropped_quietly() {
        // Arrange: the name comes first, so the framer knows to ignore the event.
        let big = "x".repeat(MAX_EVENT_BYTES * 3);
        let stream = format!("event: drop\ndata: {big}\n\nevent: keep\ndata: 2\n\n");

        // Act
        let got = frames_under_each_chunking(Some(KEEP), &stream);

        // Assert: nothing is reported for it, and the next event arrives.
        for frames in got {
            assert_eq!(frames, vec![Some(b"2".to_vec())]);
        }
    }

    #[test]
    fn an_oversized_comment_line_in_an_ignored_event_is_dropped_quietly() {
        // Arrange
        let big = "x".repeat(MAX_EVENT_BYTES * 2);
        let stream = format!("event: drop\n: {big}\ndata: 1\n\nevent: keep\ndata: 2\n\n");

        // Act
        let got = frames_under_each_chunking(Some(KEEP), &stream);

        // Assert
        for frames in got {
            assert_eq!(frames, vec![Some(b"2".to_vec())]);
        }
    }

    #[test]
    fn an_oversized_line_in_an_unnamed_or_relevant_event_is_still_reported_once() {
        // Arrange
        let big = "x".repeat(MAX_EVENT_BYTES * 3);
        let streams = [
            format!("data: {big}\n\ndata: 2\n\n"),
            format!("event: keep\ndata: {big}\n\nevent: keep\ndata: 2\n\n"),
        ];

        for stream in streams {
            // Act
            let got = frames_under_each_chunking(Some(KEEP), &stream);

            // Assert
            for frames in got {
                assert_eq!(frames, vec![None, Some(b"2".to_vec())]);
            }
        }
    }

    #[test]
    fn an_oversized_line_before_the_event_is_named_irrelevant_is_still_reported() {
        // Arrange: the line was dropped before the name could say it didn't matter,
        // so something may be missing and the event is reported as it always was.
        let big = "x".repeat(MAX_EVENT_BYTES * 3);
        let stream = format!("data: {big}\nevent: drop\n\nevent: keep\ndata: 2\n\n");

        // Act
        let got = frames_under_each_chunking(Some(KEEP), &stream);

        // Assert
        for frames in got {
            assert_eq!(frames, vec![None, Some(b"2".to_vec())]);
        }
    }

    #[test]
    fn a_framer_that_keeps_every_event_reports_an_oversized_line_in_a_named_one() {
        // Arrange: with no filter, no event is ever ignored (OpenAI Chat's parser).
        let big = "x".repeat(MAX_EVENT_BYTES * 3);
        let stream = format!("event: drop\ndata: {big}\n\nevent: keep\ndata: 2\n\n");

        // Act
        let got = frames_under_each_chunking(None, &stream);

        // Assert
        for frames in got {
            assert_eq!(frames, vec![None, Some(b"2".to_vec())]);
        }
    }

    #[test]
    fn an_ignored_event_does_not_hide_the_next_events_oversized_line() {
        // Arrange: the ignoring ends with the event, so the next one is judged on its own.
        let big = "x".repeat(MAX_EVENT_BYTES * 2);
        let stream = format!(
            "event: drop\ndata: {big}\n\nevent: keep\ndata: {big}\n\nevent: keep\ndata: 3\n\n"
        );

        // Act
        let got = frames_under_each_chunking(Some(KEEP), &stream);

        // Assert
        for frames in got {
            assert_eq!(frames, vec![None, Some(b"3".to_vec())]);
        }
    }

    #[test]
    fn an_ignored_event_of_many_small_lines_is_dropped_quietly_however_long_it_grows() {
        // Arrange: no single line is near the cap, but together they pass it.
        let line = format!("data: {}\n", "x".repeat(1000));
        let lines = line.repeat(MAX_EVENT_BYTES / 1000 + 5);
        let stream = format!("event: drop\n{lines}\nevent: keep\ndata: 2\n\n");

        // Act
        let got = frames_under_each_chunking(Some(KEEP), &stream);

        // Assert
        for frames in got {
            assert_eq!(frames, vec![Some(b"2".to_vec())]);
        }
    }

    #[test]
    fn an_unterminated_oversized_line_in_a_relevant_or_unnamed_event_is_reported_at_the_end() {
        // Arrange: upstream closes in the middle of the big line.
        let big = "x".repeat(MAX_EVENT_BYTES * 2);
        let streams = [
            (format!("event: keep\ndata: 1\n\ndata: {big}"), 1),
            (
                format!("event: keep\ndata: 1\n\nevent: keep\ndata: {big}"),
                1,
            ),
            (format!("event: keep\ndata: {big}"), 0),
        ];

        for (stream, complete_events) in streams {
            // Act
            let got = frames_under_each_chunking(Some(KEEP), &stream);

            // Assert: the events that ended, then one report for the cut-off line.
            let mut expected = vec![Some(b"1".to_vec()); complete_events];
            expected.push(None);
            for frames in got {
                assert_eq!(frames, expected);
            }
        }
    }

    #[test]
    fn an_unterminated_oversized_line_in_an_ignored_event_is_dropped_quietly_at_the_end() {
        // Arrange: upstream closes in the middle of the big line.
        let big = "x".repeat(MAX_EVENT_BYTES * 2);
        let stream = format!("event: keep\ndata: 1\n\nevent: drop\ndata: {big}");

        // Act
        let got = frames_under_each_chunking(Some(KEEP), &stream);

        // Assert
        for frames in got {
            assert_eq!(frames, vec![Some(b"1".to_vec())]);
        }
    }
}
