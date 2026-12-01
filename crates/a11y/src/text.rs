//! Text as AccessKit text runs: what lets a screen reader move by
//! character, word and line through a remote text field from the viewer's
//! mirror. Each run is a line, or part of one: AccessKit's word starts are
//! bytes, so a run holds at most 255 characters. A character here is a
//! Unicode scalar value (a toolkit with grapheme-aware carets should send its
//! own boundaries).

/// One run of text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextRun {
    /// The run's text, with the line break that ends it (if any).
    pub text: String,
    /// Each character's length in UTF-8 bytes.
    pub character_lengths: Vec<u8>,
    /// Character indices where words start: after whitespace, and at the
    /// start of a line (a line's leading whitespace is its own word).
    pub word_starts: Vec<u8>,
}

/// The most characters in one run.
pub const MAX_RUN: usize = 255;

/// Lays `text` out as runs: one per line, split every [`MAX_RUN`] characters.
pub fn text_runs(text: &str) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut lines = text.split_inclusive('\n').peekable();
    if lines.peek().is_none() {
        return vec![TextRun { text: String::new(), character_lengths: Vec::new(), word_starts: Vec::new() }];
    }
    for line in lines {
        let chars: Vec<char> = line.chars().collect();
        for (chunk_index, chunk) in chars.chunks(MAX_RUN).enumerate() {
            let start = chunk_index * MAX_RUN;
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
    fn long_lines_split_and_mid_word_chunks_have_no_word_start() {
        let line: String = "x".repeat(300);
        let runs = text_runs(&line);
        assert_eq!(runs.iter().map(|r| r.character_lengths.len()).collect::<Vec<_>>(), [255, 45]);
        assert_eq!(runs[1].word_starts, Vec::<u8>::new());
    }
}
