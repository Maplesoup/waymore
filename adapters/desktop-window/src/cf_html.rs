//! Windows' "HTML Format" (CF_HTML): a header of byte offsets before the
//! document, the fragment marked inside it. Drags carry it as bytes in
//! memory (`windows_drag.rs`); the clipboard's goes through clipboard-win.

/// The header, its offsets ten digits each so its length is fixed.
const HEADER: &str = "Version:0.9\r\nStartHTML:{sh}\r\nEndHTML:{eh}\r\nStartFragment:{sf}\r\nEndFragment:{ef}\r\n";
const BEFORE: &str = "<html><body>\r\n<!--StartFragment-->";
const AFTER: &str = "<!--EndFragment-->\r\n</body></html>";

/// `fragment` as CF_HTML's bytes (UTF-8, as the format says).
pub(crate) fn encode(fragment: &str) -> Vec<u8> {
    let header_len = HEADER
        .replace("{sh}", "0000000000")
        .replace("{eh}", "0000000000")
        .replace("{sf}", "0000000000")
        .replace("{ef}", "0000000000")
        .len();
    let start_fragment = header_len + BEFORE.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + AFTER.len();
    let header = HEADER
        .replace("{sh}", &format!("{header_len:010}"))
        .replace("{eh}", &format!("{end_html:010}"))
        .replace("{sf}", &format!("{start_fragment:010}"))
        .replace("{ef}", &format!("{end_fragment:010}"));
    let mut out = Vec::with_capacity(end_html);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(BEFORE.as_bytes());
    out.extend_from_slice(fragment.as_bytes());
    out.extend_from_slice(AFTER.as_bytes());
    out
}

/// The fragment of CF_HTML's bytes (a trailing NUL, as programs add, left
/// out), by its header's offsets, else between its comment markers.
pub(crate) fn decode(bytes: &[u8]) -> Option<String> {
    let bytes = bytes.split(|&b| b == 0).next().unwrap_or_default();
    let offset = |name: &str| -> Option<usize> {
        let at = find(bytes, name.as_bytes())? + name.len();
        let digits: Vec<u8> = bytes[at..].iter().copied().take_while(u8::is_ascii_digit).collect();
        std::str::from_utf8(&digits).ok()?.parse().ok()
    };
    let by_offsets = offset("StartFragment:").zip(offset("EndFragment:")).and_then(|(s, e)| bytes.get(s..e));
    let fragment = by_offsets.or_else(|| {
        let start = find(bytes, b"<!--StartFragment-->")? + "<!--StartFragment-->".len();
        let end = start + find(&bytes[start..], b"<!--EndFragment-->")?;
        Some(&bytes[start..end])
    })?;
    String::from_utf8(fragment.to_vec()).ok()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fragment_survives_the_format_both_ways() {
        let fragment = "<b>dragged</b> from the <i>session</i> — é";
        let bytes = encode(fragment);
        let text = std::str::from_utf8(&bytes).unwrap();
        let offset = |name: &str| text[text.find(name).unwrap() + name.len()..][..10].parse::<usize>().unwrap();
        assert_eq!(&text[offset("StartFragment:")..offset("EndFragment:")], fragment);
        assert_eq!(offset("EndHTML:"), bytes.len());
        assert_eq!(decode(&bytes).as_deref(), Some(fragment));
    }

    #[test]
    fn programs_formats_are_read_by_their_offsets_or_markers() {
        // As Chrome writes it: offsets of their own width, and a NUL after.
        let body = "<html><body><!--StartFragment-->hi <b>there</b><!--EndFragment--></body></html>";
        let header = "Version:0.9\r\nStartHTML:00000097\r\nEndHTML:00000176\r\nStartFragment:00000129\r\nEndFragment:00000144\r\n";
        assert_eq!(header.len(), 97, "the header's own length is StartHTML");
        let mut chrome = format!("{header}{body}").into_bytes();
        chrome.push(0);
        assert_eq!(decode(&chrome).as_deref(), Some("hi <b>there</b>"));
        // No usable offsets: the markers.
        assert_eq!(decode(b"Version:0.9\r\n<!--StartFragment-->x<!--EndFragment-->").as_deref(), Some("x"));
        assert_eq!(decode(b"not html"), None);
    }
}
