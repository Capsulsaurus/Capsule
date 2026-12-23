//! The tables of the design pages that are written from the code.
//!
//! A generated table sits between two comments on its page, `<!-- table:NAME:start -->` and
//! `<!-- table:NAME:end -->`, and everything around it is prose written by hand. The rows come
//! from [`version_registry`] and
//! [`signature_coverage`], which also prove that they are complete.

use std::fs;
use std::path::Path;

use eyre::{Context, ContextCompat, Result, bail};
use tracing::info;

use crate::{signature_coverage, version_registry};

/// One generated table and the name of its markers.
pub(crate) struct Table {
    pub(crate) name: &'static str,
    pub(crate) markdown: String,
}

/// Every page with generated tables.
fn pages(root: &Path) -> Result<Vec<(&'static str, Vec<Table>)>> {
    Ok(vec![
        (version_registry::PAGE, version_registry::tables(root)?),
        (signature_coverage::PAGE, signature_coverage::tables(root)?),
    ])
}

/// Write the tables, or in `check` mode verify that the committed pages hold them.
pub(crate) fn run(root: &Path, check: bool) -> Result<()> {
    for (page, tables) in pages(root)? {
        let path = root.join(page);
        let committed = fs::read_to_string(&path).with_context(|| format!("reading {page}"))?;
        let mut written = committed.clone();
        for table in &tables {
            written = splice(&written, table).with_context(|| format!("in {page}"))?;
        }
        if written == committed {
            info!(page, tables = tables.len(), "the tables are up to date");
        } else if check {
            bail!("{page} has a stale table; run `mise run doc-tables` and commit the result");
        } else {
            fs::write(&path, written).with_context(|| format!("writing {page}"))?;
            info!(page, tables = tables.len(), "wrote the tables");
        }
    }
    Ok(())
}

/// `page` with `table` between its markers.
fn splice(page: &str, table: &Table) -> Result<String> {
    let start = format!("<!-- table:{}:start -->\n", table.name);
    let end = format!("<!-- table:{}:end -->", table.name);
    let (before, rest) = page
        .split_once(&start)
        .with_context(|| format!("no `{}`", start.trim_end()))?;
    let (_, after) = rest
        .split_once(&end)
        .with_context(|| format!("no `{end}`"))?;
    Ok(format!("{before}{start}\n{}\n{end}{after}", table.markdown))
}

/// A Markdown table, padded so that a changed cell shows as one changed line where it can.
pub(crate) fn markdown(header: &[&str], rows: &[Vec<String>]) -> String {
    let width = |column: usize| {
        rows.iter()
            .map(|row| row[column].chars().count())
            .chain([header[column].chars().count(), 3])
            .max()
            .unwrap_or(3)
    };
    let widths: Vec<usize> = (0..header.len()).map(width).collect();
    let line = |cells: Vec<&str>| {
        let padded: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        format!("| {} |\n", padded.join(" | "))
    };
    let rule: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
    let mut out = line(header.to_vec());
    out += &line(rule.iter().map(String::as_str).collect());
    for row in rows {
        out += &line(row.iter().map(String::as_str).collect());
    }
    out
}

#[cfg(test)]
mod tests;
