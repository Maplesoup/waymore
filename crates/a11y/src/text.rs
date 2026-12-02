//! Text as AccessKit text runs: what lets a screen reader move by
//! character, word and line through a remote text field from the viewer's
//! mirror. Each run is a line, or part of one: AccessKit's word starts are
//! bytes, so a run holds at most 255 characters, and a line the toolkit
//! wraps on screen splits where each screen line starts (AccessKit takes a
//! run as one screen line: its geometry runs along it). A character here is a
//! Unicode scalar value (a toolkit with grapheme-aware carets should send its
//! own boundaries).

/// One run of text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextRun {
    /// The run's text, with the line break that ends it (if any).
    pub text: String,
    /// Bound: one per character of the run, at most MAX_RUN (runs are split there).
    /// Each character's length in UTF-8 bytes.
    pub character_lengths: Vec<u8>,
    /// Bound: at most one per character of the run (MAX_RUN).
    /// Character indices where words start: after whitespace, and at the
    /// start of a line (a line's leading whitespace is its own word).
    pub word_starts: Vec<u8>,
}

/// The most characters in one run.
pub const MAX_RUN: usize = 255;

/// Lays `text` out as runs: one per line, split every [`MAX_RUN`] characters.
pub fn text_runs(text: &str) -> Vec<TextRun> {
    text_runs_at(text, &[])
}

/// As [`text_runs`], also splitting where each of `wraps` (character
/// offsets in `text`, where the toolkit starts a new screen line) falls.
pub fn text_runs_at(text: &str, wraps: &[usize]) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut lines = text.split_inclusive('\n').peekable();
    if lines.peek().is_none() {
        return vec![TextRun { text: String::new(), character_lengths: Vec::new(), word_starts: Vec::new() }];
    }
    let mut line_start = 0;
    for line in lines {
        let chars: Vec<char> = line.chars().collect();
        // Where runs start in this line: wraps inside it, and every MAX_RUN
        // characters since the last start.
        let mut starts = vec![0];
        let mut inner: Vec<usize> =
            wraps.iter().filter(|&&w| w > line_start && w < line_start + chars.len()).map(|&w| w - line_start).collect();
        inner.sort_unstable();
        inner.dedup();
        inner.push(chars.len());
        for next in inner {
            while next - starts.last().copied().unwrap_or(0) > MAX_RUN {
                starts.push(starts.last().copied().unwrap_or(0) + MAX_RUN);
            }
            if next < chars.len() {
                starts.push(next);
            }
        }
        line_start += chars.len();
        let bounds: Vec<(usize, usize)> =
            starts.iter().enumerate().map(|(i, &s)| (s, starts.get(i + 1).copied().unwrap_or(chars.len()))).collect();
        for (start, end) in bounds {
            let chunk = &chars[start..end];
            let word_starts = (0..chunk.len())
                .filter(|&i| {
                    let at = start + i;
                    let c = chars[at];
                    if at == 0 {
                        return true;
                    }
                    let before = chars[at - 1];
                    !c.is_whitespace() && before.is_whitespace()
                })
                .map(|i| i as u8)
                .collect();
            runs.push(TextRun {
                text: chunk.iter().collect(),
                character_lengths: chunk.iter().map(|c| c.len_utf8() as u8).collect(),
                word_starts,
            });
        }
    }
    runs
}

/// The run and character index of character `offset` of the whole text
/// (clamped to its end). At a line break the position is on the break.
pub fn position_in_runs(runs: &[TextRun], offset: usize) -> (usize, usize) {
    let mut left = offset;
    for (i, run) in runs.iter().enumerate() {
        let n = run.character_lengths.len();
        if left < n || i + 1 == runs.len() {
            return (i, left.min(n));
        }
        left -= n;
    }
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_become_runs_with_words() {
        let runs = text_runs("  hello wörld\nok");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].text, "  hello wörld\n");
        assert_eq!(runs[0].character_lengths.iter().map(|&l| usize::from(l)).sum::<usize>(), runs[0].text.len());
        assert_eq!(runs[0].word_starts, [0, 2, 8]);
        assert_eq!(runs[1].word_starts, [0]);
        assert_eq!(position_in_runs(&runs, 0), (0, 0));
        assert_eq!(position_in_runs(&runs, 14), (1, 0));
        assert_eq!(position_in_runs(&runs, 99), (1, 2));
        assert_eq!(text_runs("").len(), 1, "an empty field still has a run for the caret");
    }

    #[test]
    fn wrapped_lines_split_where_screen_lines_start() {
        let runs = text_runs_at("one two three\nfour five", &[4, 8, 19, 99]);
        let texts: Vec<&str> = runs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["one ", "two ", "three\n", "four ", "five"]);
        assert_eq!(runs[1].word_starts, [0], "a screen line starts with a word");
        let long: String = "y".repeat(600);
        let lens: Vec<usize> = text_runs_at(&long, &[100]).iter().map(|r| r.character_lengths.len()).collect();
        assert_eq!(lens, [100, 255, 245]);
    }

    #[test]
    fn long_lines_split_and_mid_word_chunks_have_no_word_start() {
        let line: String = "x".repeat(300);
        let runs = text_runs(&line);
        assert_eq!(runs.iter().map(|r| r.character_lengths.len()).collect::<Vec<_>>(), [255, 45]);
        assert_eq!(runs[1].word_starts, Vec::<u8>::new());
    }
}
