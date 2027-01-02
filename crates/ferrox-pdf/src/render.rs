//! A PDF's text as one reply: whole pages, as many as fit.

use std::fmt::Write;

use crate::{PdfText, Stopped};

/// One reply's worth of a PDF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    /// The page to ask from for more, if there is more.
    pub next_page: Option<u32>,
}

/// Pages from `from_page` (1 is the first) while their text costs at most
/// `max`, by `cost`: the caller's estimate of tokens. Characters alone would
/// let a Chinese document through at four times the size of an English one.
/// A single page larger than `max` is cut, and says so.
pub fn render(
    text: &PdfText,
    from_page: u32,
    max: usize,
    cost: impl Fn(&str) -> usize,
) -> Rendered {
    let read = text.pages.len() as u32;
    let total = text.total_pages.max(read);
    let from = from_page.max(1);
    let plural = if total == 1 { "" } else { "s" };
    let mut out = format!("[PDF, {total} page{plural}]\n");
    if from > read {
        let _ = write!(out, "[There is no page {from}: ");
        match text.stopped {
            None => out.push_str("that is past the end.]\n"),
            Some(_) => {
                let _ = writeln!(out, "only pages 1-{read} were read.]");
            }
        }
        return Rendered {
            text: out,
            next_page: None,
        };
    }

    let mut used = 0;
    let mut last = from - 1;
    for (number, page) in (from..).zip(&text.pages[(from - 1) as usize..]) {
        let price = cost(page);
        if number > from && used + price > max {
            break;
        }
        let _ = writeln!(out, "--- page {number} ---");
        if price > max {
            out.push_str(cut(page, max, &cost));
            out.push_str("\n[The rest of this page is too long to return.]\n");
        } else {
            out.push_str(page.trim_end());
            out.push('\n');
        }
        used += price;
        last = number;
    }

    let next_page = (last < read).then_some(last + 1);
    if from > 1 || next_page.is_some() {
        let _ = writeln!(out, "[Pages {from}-{last} of {total}.]");
    }
    if next_page.is_none() {
        match text.stopped {
            None => {}
            Some(Stopped::PageLimit) => {
                let _ = writeln!(out, "[Only the first {read} of {total} pages were read.]");
            }
            Some(Stopped::CharLimit) => {
                let _ = writeln!(
                    out,
                    "[The document has too much text: reading stopped at page {read} of {total}.]"
                );
            }
            Some(Stopped::Early) => {
                let _ = writeln!(
                    out,
                    "[Reading took too long or too much memory: it stopped after page {read} \
                     of {total}.]"
                );
            }
        }
    }
    Rendered {
        text: out,
        next_page,
    }
}

/// The longest start of `page` that costs at most `max`.
fn cut<'a>(page: &'a str, max: usize, cost: &impl Fn(&str) -> usize) -> &'a str {
    let ends: Vec<usize> = page.char_indices().map(|(i, _)| i).collect();
    let fits = ends.partition_point(|&end| cost(&page[..end]) <= max);
    &page[..ends.get(fits.saturating_sub(1)).copied().unwrap_or(0)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(pages: &[&str]) -> PdfText {
        PdfText {
            pages: pages.iter().map(|p| p.to_string()).collect(),
            total_pages: pages.len() as u32,
            stopped: None,
        }
    }

    fn chars(s: &str) -> usize {
        s.chars().count()
    }

    #[test]
    fn a_reply_holds_whole_pages_and_names_the_next_one() {
        let d = doc(&["aaaa", "bbbb", "cccc"]);
        let first = render(&d, 1, 9, chars);
        assert_eq!(
            first.text,
            "[PDF, 3 pages]\n--- page 1 ---\naaaa\n--- page 2 ---\nbbbb\n[Pages 1-2 of 3.]\n"
        );
        assert_eq!(first.next_page, Some(3));
        let rest = render(&d, 3, 9, chars);
        assert!(rest.text.contains("--- page 3 ---\ncccc"), "{}", rest.text);
        assert_eq!(rest.next_page, None);
    }

    #[test]
    fn one_page_larger_than_a_reply_is_cut_and_says_so() {
        let got = render(&doc(&["日本語テキストです", "two"]), 1, 3, chars);
        assert!(got.text.contains("---\n日本語\n[The rest of this page"));
        assert_eq!(got.next_page, Some(2));
    }

    #[test]
    fn asking_past_the_end_or_past_what_was_read_says_which() {
        let mut d = doc(&["a"]);
        assert!(render(&d, 2, 9, chars).text.contains("past the end"));
        d.total_pages = 9;
        d.stopped = Some(Stopped::Early);
        assert!(render(&d, 2, 9, chars).text.contains("only pages 1-1"));
        assert!(render(&d, 1, 9, chars)
            .text
            .contains("it stopped after page 1 of 9"));
    }
}
