//! The summary a person reads after an import or its dry run: one fact on each line with its number
//! first, and what needs a look apart from the plain totals.

/// Above the facts that need a look.
pub(crate) const NEEDS_ATTENTION: &str = "Needs attention:";

/// A number and what it counts.
type Fact = (usize, String);

/// What a run did, or would do, in numbers.
#[derive(Debug, Default)]
pub(crate) struct Facts {
    plain: Vec<Fact>,
    attention: Vec<Fact>,
}

/// `one` for a count of one, else `many`.
fn worded(count: usize, one: &str, many: &str) -> String {
    if count == 1 { one } else { many }.to_owned()
}

impl Facts {
    /// Say a total even if it is zero.
    pub(crate) fn total(&mut self, count: usize, one: &str, many: &str) {
        self.plain.push((count, worded(count, one, many)));
    }

    /// Say `count`, unless it is zero.
    pub(crate) fn plain(&mut self, count: usize, one: &str, many: &str) {
        if count > 0 {
            self.total(count, one, many);
        }
    }

    /// Say `count` among what needs a look, unless it is zero.
    pub(crate) fn attention(&mut self, count: usize, one: &str, many: &str) {
        if count > 0 {
            self.attention.push((count, worded(count, one, many)));
        }
    }

    /// The lines, with the numbers right above each other. Only of a run that `ended`, and was not
    /// stopped, can it be said that nothing needs a look.
    pub(crate) fn lines(&self, ended: bool) -> Vec<String> {
        let all = self.plain.iter().chain(&self.attention);
        let width = all.map(|(count, _)| count.to_string().len()).max();
        let width = width.unwrap_or_default();
        let line = |(count, what): &Fact| format!("  {count:>width$} {what}");
        let mut lines: Vec<String> = self.plain.iter().map(line).collect();
        if self.attention.is_empty() {
            if ended {
                lines.push("Nothing needs attention.".to_owned());
            }
        } else {
            lines.push(NEEDS_ATTENTION.to_owned());
            lines.extend(self.attention.iter().map(line));
        }
        lines
    }
}

#[cfg(test)]
mod tests;
