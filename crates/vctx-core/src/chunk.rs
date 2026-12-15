//! Markdown-aware chunking.
//!
//! Rules:
//! - Split at heading boundaries: a heading always starts a new chunk.
//! - Never split inside a fenced code block.
//! - Greedily pack blocks into a chunk up to [`MAX_CHUNK_CHARS`]; overflow
//!   starts a new chunk that still carries the heading trail.
//!
//! Each chunk carries its heading trail (`Guides > Deploy > Rollbacks`) so
//! retrieval can show *where* a passage lives, and so the embedder sees the
//! section context, not just the paragraph.

use crate::model::Chunk;

/// Soft upper bound on chunk size. Small enough for precise retrieval,
/// large enough that most sections stay whole.
pub const MAX_CHUNK_CHARS: usize = 1600;

/// Chunk a markdown document into retrieval passages.
pub fn chunk_markdown(md: &str) -> Vec<Chunk> {
    let blocks = split_blocks(md);
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut headings: [Option<String>; 7] = Default::default(); // index 1..=6
    let mut current: Vec<String> = Vec::new();
    let mut current_len = 0usize;

    for block in blocks {
        if let Some((level, title)) = parse_heading(&block) {
            flush(&mut chunks, &headings, &mut current, &mut current_len);
            headings[level] = Some(title.clone());
            if level < 6 {
                headings[level + 1..].fill(None);
            }
            // Keep the heading itself in the chunk text so keyword search
            // can match section titles.
            current.push(block.clone());
            current_len += block.chars().count();
            continue;
        }

        let len = block.chars().count();
        if !current.is_empty() && current_len + len > MAX_CHUNK_CHARS {
            flush(&mut chunks, &headings, &mut current, &mut current_len);
        }
        current.push(block);
        current_len += len;
    }
    flush(&mut chunks, &headings, &mut current, &mut current_len);

    if chunks.is_empty() && !md.trim().is_empty() {
        chunks.push(Chunk {
            text: md.trim().to_string(),
            heading_trail: String::new(),
        });
    }
    chunks
}

/// Push the accumulated blocks as one chunk and reset the buffer.
fn flush(
    chunks: &mut Vec<Chunk>,
    headings: &[Option<String>; 7],
    current: &mut Vec<String>,
    current_len: &mut usize,
) {
    if !current.is_empty() {
        chunks.push(Chunk {
            text: current.join("\n\n"),
            heading_trail: heading_trail(headings),
        });
        current.clear();
        *current_len = 0;
    }
}

/// `Root > Section > Subsection` for the current heading stack.
fn heading_trail(headings: &[Option<String>; 7]) -> String {
    headings[1..]
        .iter()
        .filter_map(|h| h.as_deref())
        .collect::<Vec<_>>()
        .join(" > ")
}

/// Split the document into blocks. A block is a fenced code block (kept
/// whole), a heading line, or a paragraph between blank lines.
fn split_blocks(md: &str) -> Vec<String> {
    let mut blocks: Vec<String> = Vec::new();
    let mut buf: Vec<&str> = Vec::new();
    let mut fence: Option<String> = None; // opening fence, e.g. "```"

    for line in md.lines() {
        match &fence {
            Some(open) => {
                buf.push(line);
                if is_fence_close(line, open) {
                    blocks.push(buf.join("\n"));
                    buf.clear();
                    fence = None;
                }
            }
            None => {
                if let Some(o) = fence_open(line) {
                    if !buf.is_empty() {
                        blocks.push(buf.join("\n").trim().to_string());
                        buf.clear();
                    }
                    buf.push(line);
                    fence = Some(o);
                } else if line.trim().is_empty() {
                    if !buf.is_empty() {
                        blocks.push(buf.join("\n").trim().to_string());
                        buf.clear();
                    }
                } else {
                    buf.push(line);
                }
            }
        }
    }
    if !buf.is_empty() {
        blocks.push(buf.join("\n").trim().to_string());
    }
    blocks
}

fn fence_open(line: &str) -> Option<String> {
    let t = line.trim_start();
    if t.starts_with("```") || t.starts_with("~~~") {
        Some(t.chars().take_while(|c| *c == '`' || *c == '~').collect())
    } else {
        None
    }
}

fn is_fence_close(line: &str, open: &str) -> bool {
    let t = line.trim();
    t.len() >= open.len() && t.chars().all(|c| c == open.chars().next().unwrap())
}

/// Parse an ATX heading block into (level, title).
fn parse_heading(block: &str) -> Option<(usize, String)> {
    let line = block.lines().next()?;
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes)
        && line.chars().nth(hashes) == Some(' ')
        && block.lines().count() == 1
    {
        Some((hashes, line[hashes..].trim().to_string()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_start_new_chunks_and_build_trail() {
        let md = "# Guide\n\nintro text\n\n## Deploy\n\ndeploy steps\n";
        let chunks = chunk_markdown(md);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].heading_trail, "Guide");
        assert!(chunks[0].text.contains("intro text"));
        assert_eq!(chunks[1].heading_trail, "Guide > Deploy");
        assert!(chunks[1].text.contains("deploy steps"));
    }

    #[test]
    fn code_fences_are_never_split() {
        let mut md = String::from("# Big\n\n");
        md.push_str("```rust\n");
        for _ in 0..200 {
            md.push_str("let x = 1;\n");
        }
        md.push_str("```\n");
        let chunks = chunk_markdown(&md);
        for c in &chunks {
            let fences = c.text.matches("```").count();
            assert_eq!(fences % 2, 0, "chunk split inside a code fence");
        }
    }

    #[test]
    fn long_sections_overflow_into_new_chunks() {
        let mut md = String::from("# Title\n\n");
        for _ in 0..50 {
            md.push_str(&"word ".repeat(200));
            md.push_str("\n\n");
        }
        let chunks = chunk_markdown(&md);
        assert!(chunks.len() > 3);
        assert!(chunks.iter().all(|c| c.heading_trail == "Title"));
    }

    #[test]
    fn heading_levels_reset_deeper_levels() {
        let md = "# A\n\n## B\n\n### C\n\n## D\n\ntext\n";
        let chunks = chunk_markdown(md);
        let last = chunks.last().unwrap();
        assert_eq!(last.heading_trail, "A > D");
    }

    #[test]
    fn empty_document_yields_no_chunks() {
        assert!(chunk_markdown("").is_empty());
        assert!(chunk_markdown("   \n\n  ").is_empty());
    }
}
