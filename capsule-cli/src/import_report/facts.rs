//! The summary a person reads after an import or its dry run: one fact on each line with its number
//! first, and what needs a look apart from the plain totals.

/// Above the facts that need a look.
pub(crate) const NEEDS_ATTENTION: &str = "Needs attention:";

/// How many of the files of a fact are named below it.
const NAMED: usize = 3;

/// A number and what it counts.
#[derive(Debug)]
struct Fact {
    count: usize,
    what: String,
    /// Which files they are, or the first of them.
    named: Vec<String>,
    /// Where those are listed that are not named.
    rest_in: &'static str,
}

impl Fact {
    const fn new(count: usize, what: String) -> Self {
        Self {
            count,
            what,
            named: Vec::new(),
            rest_in: "",
        }
    }

    fn lines(&self, width: usize) -> Vec<String> {
        let mut lines = vec![format!("  {:>width$} {}", self.count, self.what)];
        let indent = width + 5;
        lines.extend(
            self.named
                .iter()
                .map(|path| format!("{:indent$}{path}", "")),
        );
        let rest = self.count.saturating_sub(self.named.len());
        if rest > 0 && !self.named.is_empty() {
            let rest_in = self.rest_in;
            lines.push(format!("{:indent$}and {rest} more; {rest_in}", ""));
        }
        lines
    }
}

/// What a run did, or would do, in numbers.
#[derive(Debug, Default)]
pub(crate) struct Facts {
    plain: Vec<Fact>,
    attention: Vec<Fact>,
    /// Whether the last fact that needs a look had a count, and so has a line.
    is_said: bool,
}

/// `one` for a count of one, else `many`.
fn worded(count: usize, one: &str, many: &str) -> String {
    if count == 1 { one } else { many }.to_owned()
}

impl Facts {
    /// Say a total even if it is zero.
    pub(crate) fn total(&mut self, count: usize, one: &str, many: &str) {
        self.plain.push(Fact::new(count, worded(count, one, many)));
    }

    /// Say `count`, unless it is zero.
    pub(crate) fn plain(&mut self, count: usize, one: &str, many: &str) {
        if count > 0 {
            self.total(count, one, many);
        }
    }

    /// Say `count` among what needs a look, unless it is zero.
    pub(crate) fn attention(&mut self, count: usize, one: &str, many: &str) {
        self.is_said = count > 0;
        if self.is_said {
            self.attention
                .push(Fact::new(count, worded(count, one, many)));
        }
    }

    /// Name the files that the last [`attention`](Self::attention) is about: the first of `paths`, and
    /// `rest_in`, a sentence that says where all of them are. Nothing is named of a fact that was not
    /// said because its count is zero.
    pub(crate) fn named<'p>(
        &mut self,
        paths: impl IntoIterator<Item = &'p str>,
        rest_in: &'static str,
    ) {
        let named: Vec<String> = paths.into_iter().take(NAMED).map(str::to_owned).collect();
        if let Some(fact) = self.attention.last_mut().filter(|_| self.is_said) {
            fact.named = named;
            fact.rest_in = rest_in;
        }
    }

    /// The lines, with the numbers right above each other. Only of a run that `ended`, and was not
    /// stopped, can it be said that nothing needs a look.
    pub(crate) fn lines(&self, ended: bool) -> Vec<String> {
        let all = self.plain.iter().chain(&self.attention);
        let width = all.map(|fact| fact.count.to_string().len()).max();
        let width = width.unwrap_or_default();
        let lines_of = |fact: &Fact| fact.lines(width);
        let mut lines: Vec<String> = self.plain.iter().flat_map(lines_of).collect();
        if self.attention.is_empty() {
            if ended {
                lines.push("Nothing needs attention.".to_owned());
            }
        } else {
            lines.push(NEEDS_ATTENTION.to_owned());
            lines.extend(self.attention.iter().flat_map(lines_of));
        }
        lines
    }
}

#[cfg(test)]
mod tests;
