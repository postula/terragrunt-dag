//! Pack standalone Markdown blocks into UTF-8 byte budgets.

use super::Result;

pub(super) struct Pages {
    pub limit: usize,
    pub parts: Vec<String>,
}

impl Pages {
    pub fn push(&mut self, block: String) -> Result<()> {
        if block.len() > self.limit {
            return Err("Report heading or summary exceeds the page budget".into());
        }
        if let Some(page) = self.parts.last_mut()
            && page.len() + 2 + block.len() <= self.limit
        {
            page.push_str("\n\n");
            page.push_str(&block);
        } else {
            self.parts.push(block);
        }
        Ok(())
    }

    pub fn table(&mut self, heading: &str, rows: impl Iterator<Item = String>) -> Result<()> {
        let mut table = heading.to_owned();
        for row in rows {
            if table.len() + 1 + row.len() > self.limit && table.len() > heading.len() {
                self.push(table)?;
                table = heading.to_owned();
            }
            table.push('\n');
            table.push_str(&row);
        }
        self.push(table)
    }

    pub fn details(&mut self, label: &str, mut text: &str) -> Result<()> {
        let mut suffix = "";
        while !text.is_empty() {
            let opening = format!("<details><summary>{label}{suffix}</summary>\n\n");
            let closing = "\n\n</details>";
            let available = self.limit.saturating_sub(opening.len() + closing.len());
            let (mut block, mut rest) = fenced(text, available)?;
            // Only split across the current page if a fresh page also needs a split.
            if suffix.is_empty()
                && !rest.is_empty()
                && let Some(page) = self.parts.last()
                && let Ok((first, tail)) = fenced(text, available.saturating_sub(page.len() + 2))
                && text[..text.len() - tail.len()].ends_with('\n')
            {
                (block, rest) = (first, tail);
            }
            self.push(format!("{opening}{block}{closing}"))?;
            text = rest;
            suffix = " (continued)";
        }
        Ok(())
    }
}

// Include both fences in the fit calculation. A split can put any run of
// delimiters at the start of a line, so the fence must exceed every such run.
pub(super) fn fenced(text: &str, budget: usize) -> Result<(String, &str)> {
    let mut runs = [0usize; 2];
    let mut widths = [3usize; 2];
    let mut end = 0;
    let mut line = 0;
    let mut selected = ('`', 3);
    let markers = ['`', '~'];
    for (offset, ch) in text.char_indices() {
        for (i, marker) in markers.iter().enumerate() {
            runs[i] = if ch == *marker {
                runs[i] + 1
            } else {
                0
            };
            widths[i] = widths[i].max(runs[i] + 1);
        }
        let i = usize::from(widths[1] < widths[0]);
        let next = offset + ch.len_utf8();
        if next + 2 * widths[i] + 2 > budget {
            break;
        }
        selected = (markers[i], widths[i]);
        end = next;
        if ch == '\n' {
            line = end;
        }
    }
    if end == 0 {
        return Err("Page too small for a label and fenced content".into());
    }
    if end < text.len() && line > 0 {
        end = line;
    }
    let (chunk, rest) = text.split_at(end);
    let fence = selected.0.to_string().repeat(selected.1);
    Ok((format!("{fence}\n{chunk}\n{fence}"), rest))
}
