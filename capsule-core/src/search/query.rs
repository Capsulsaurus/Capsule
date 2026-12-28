//! The query grammar: text to a syntax tree and back (SSoT: [Search], rules Q1 to Q6 and C2).
//!
//! The parser is total. Every input gives a tree, and what could not be read is reported beside it
//! as a [`Diagnostic`]. A tree the parser made prints as text that parses to the same tree.
//!
//! [Search]: https://docs/design/search/

use std::fmt::{self, Write as _};

use jiff::civil::{Date, DateTime, Time};
use serde::Serialize;

use crate::sidecar::predicate::{MAX_DEPTH, MAX_TERMS};

/// The longest query read, in bytes.
pub const MAX_QUERY_BYTES: usize = 1024;

/// A parsed query. An empty one has no tree and matches everything.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Query {
    /// The tree.
    pub expr: Option<Expr>,
    /// What was dropped or read as plain text.
    pub diagnostics: Vec<Diagnostic>,
}

/// A node. `And` and `Or` have at least two children, and none of their own kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Expr {
    /// Every child.
    And(Vec<Self>),
    /// Any child.
    Or(Vec<Self>),
    /// Not the child.
    Not(Box<Self>),
    /// One condition.
    Atom(Atom),
}

/// One condition: what a chip shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Atom {
    /// A word or a phrase.
    Text(String),
    /// `@name`: a person or a label.
    Mention(String),
    /// `#name`: a label.
    Label(String),
    /// `person:name`.
    Person(String),
    /// `album:name`.
    Album(String),
    /// `from:name`: a camera or a device.
    From(String),
    /// `camera:name`.
    Camera(String),
    /// `lens:name`.
    Lens(String),
    /// `near:place`.
    Near(String),
    /// Before the period starts.
    Before(Period),
    /// After it ends.
    After(Period),
    /// Within it.
    On(Period),
    /// It has this.
    Has(Feature),
    /// It is this.
    Is(State),
    /// The rating.
    Rating(Comparison),
    /// The sensitivity.
    Iso(Comparison),
}

/// Declares a closed set of words a key takes.
macro_rules! words {
    ($(#[$meta:meta])* $name:ident { $( $(#[$vmeta:meta])* $variant:ident = $word:literal, )+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $( $(#[$vmeta])* $variant, )+ }

        impl $name {
            /// Every word, in the order a picker offers them.
            pub const ALL: &[Self] = &[$( Self::$variant, )+];

            /// The word as a query spells it.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $( Self::$variant => $word, )+ }
            }

            fn parse(word: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|w| w.as_str().eq_ignore_ascii_case(word))
            }
        }
    };
}

words! {
    /// What `has:` takes.
    Feature {
        /// A location.
        Location = "location",
        /// A caption.
        Caption = "caption",
        /// A label at any level.
        Label = "label",
        /// Moving pictures: a video or a Live Photo.
        Video = "video",
    }
}

words! {
    /// What `is:` takes.
    State {
        /// Rated 5.
        Favorite = "favorite",
        /// Culled as a keeper.
        Pick = "pick",
        /// Without a culling flag, so still to review.
        Neutral = "neutral",
        /// Culled for removal.
        Reject = "reject",
        /// A RAW original.
        Raw = "raw",
        /// A still.
        Photo = "photo",
        /// A video.
        Video = "video",
        /// A Live Photo.
        Live = "live",
        /// A screenshot.
        Screenshot = "screenshot",
        /// Hidden; only in the Hidden view.
        Hidden = "hidden",
    }
}

/// A year, a month or a day, on the clock where the photo was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period {
    first: Date,
    precision: Precision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Precision {
    Year,
    Month,
    Day,
}

impl Period {
    /// `2024`, `2024-06` or `2024-06-01`, with either `-` or `/`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let separator = if text.contains('/') { '/' } else { '-' };
        let mut numbers = Vec::new();
        for (i, part) in text.split(separator).enumerate() {
            let digits = if i == 0 { 4 } else { 2 };
            if part.len() != digits || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            numbers.push(part.parse::<i16>().ok()?);
        }
        let (precision, month, day) = match numbers[..] {
            [_] => (Precision::Year, 1, 1),
            [_, month] => (Precision::Month, month, 1),
            [_, month, day] => (Precision::Day, month, day),
            _ => return None,
        };
        let first = Date::new(numbers[0], month.try_into().ok()?, day.try_into().ok()?).ok()?;
        let period = Self { first, precision };
        // Year 0 and the last year the calendar has, whose end has no date.
        (numbers[0] > 0 && period.after().is_some()).then_some(period)
    }

    fn after(self) -> Option<Date> {
        let step = match self.precision {
            Precision::Year => jiff::Span::new().years(1),
            Precision::Month => jiff::Span::new().months(1),
            Precision::Day => jiff::Span::new().days(1),
        };
        self.first.checked_add(step).ok()
    }

    /// When it starts.
    #[must_use]
    pub fn start(self) -> DateTime {
        self.first.to_datetime(Time::midnight())
    }

    /// When the next one starts.
    #[must_use]
    pub fn end(self) -> DateTime {
        self.after()
            .unwrap_or(Date::MAX)
            .to_datetime(Time::midnight())
    }
}

impl fmt::Display for Period {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (year, month) = (self.first.year(), self.first.month());
        match self.precision {
            Precision::Year => write!(f, "{year:04}"),
            Precision::Month => write!(f, "{year:04}-{month:02}"),
            Precision::Day => write!(f, "{year:04}-{month:02}-{:02}", self.first.day()),
        }
    }
}

impl Serialize for Period {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.collect_str(self)
    }
}

/// A number and how to compare with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    /// This number.
    Eq(u32),
    /// More than it.
    Gt(u32),
    /// At least it.
    Gte(u32),
    /// Less than it.
    Lt(u32),
    /// At most it.
    Lte(u32),
}

impl Comparison {
    fn parse(text: &str) -> Option<Self> {
        type Make = fn(u32) -> Comparison;
        let operators: [(&str, Make); 5] = [
            (">=", Self::Gte),
            ("<=", Self::Lte),
            (">", Self::Gt),
            ("<", Self::Lt),
            ("=", Self::Eq),
        ];
        let (make, digits) = operators
            .iter()
            .find_map(|(op, make)| Some((*make, text.strip_prefix(op)?)))
            .unwrap_or((Self::Eq, text));
        let digits_only = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
        digits_only.then(|| digits.parse().ok().map(make))?
    }
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Eq(n) => write!(f, "{n}"),
            Self::Gt(n) => write!(f, ">{n}"),
            Self::Gte(n) => write!(f, ">={n}"),
            Self::Lt(n) => write!(f, "<{n}"),
            Self::Lte(n) => write!(f, "<={n}"),
        }
    }
}

/// Something the user should know about their query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    /// What.
    #[serde(flatten)]
    pub kind: DiagnosticKind,
    /// The part of the query it is about.
    pub text: String,
}

/// What a [`Diagnostic`] says. The message is English; an app words its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagnosticKind {
    /// Past [`MAX_QUERY_BYTES`]; the rest was dropped.
    #[error("the query is longer than {MAX_QUERY_BYTES} bytes, and the rest was left out")]
    TooLong,
    /// Past a limit of the predicate; this part was dropped.
    #[error("the query has too many parts, and this one was left out")]
    TooMany,
    /// Nested past a limit; this part was dropped.
    #[error("the query has too many parentheses inside each other")]
    TooDeep,
    /// The quote was closed at the end.
    #[error("the quote is not closed")]
    UnclosedQuote,
    /// The parenthesis was dropped.
    #[error("the parenthesis has no partner")]
    UnmatchedParenthesis,
    /// The operator was dropped.
    #[error("the operator needs a word on both sides")]
    DanglingOperator,
    /// Read as plain text.
    #[error("there is no such filter, so it was searched as text")]
    UnknownKey,
    /// Read as plain text.
    #[error("the filter does not take this value, so it was searched as text")]
    BadValue,
    /// Read as plain text: day and month could be either way round.
    #[error("write the date as 2024-06-01; it was searched as text")]
    AmbiguousDate,
    /// `is:hidden` outside the Hidden view. Nothing was searched.
    #[error("hidden photos are searched only in the Hidden view")]
    HiddenElsewhere,
    /// No people yet, so this matches nothing.
    #[error("people are not recognised yet; use #name for a label")]
    NoPeople,
    /// Nothing has this name, so this matches nothing.
    #[error("nothing has this name{}", .suggestion.as_ref().map_or(String::new(), |s| format!("; did you mean {s:?}?")))]
    Unresolved {
        /// The closest name, offered and not applied.
        suggestion: Option<String>,
    },
}

/// A key, and what it makes of its value.
type Key<T> = (&'static str, fn(T) -> Atom);

const TEXT_KEYS: [Key<String>; 9] = [
    ("tag", Atom::Label),
    ("label", Atom::Label),
    ("person", Atom::Person),
    ("album", Atom::Album),
    ("in", Atom::Album),
    ("from", Atom::From),
    ("camera", Atom::Camera),
    ("lens", Atom::Lens),
    ("near", Atom::Near),
];
const DATE_KEYS: [Key<Period>; 4] = [
    ("before", Atom::Before),
    ("after", Atom::After),
    ("on", Atom::On),
    ("during", Atom::On),
];
const NUMBER_KEYS: [Key<Comparison>; 2] = [("rating", Atom::Rating), ("iso", Atom::Iso)];

/// Every key, for completion.
#[must_use]
pub fn keys() -> Vec<&'static str> {
    TEXT_KEYS
        .iter()
        .map(|(key, _)| *key)
        .chain(DATE_KEYS.iter().map(|(key, _)| *key))
        .chain(NUMBER_KEYS.iter().map(|(key, _)| *key))
        .chain(["has", "is"])
        .collect()
}

fn is_key(word: &str) -> bool {
    keys().iter().any(|key| key.eq_ignore_ascii_case(word))
}

impl Query {
    /// Read `text`. Never fails.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let kept = &text[..text.floor_char_boundary(MAX_QUERY_BYTES)];
        let mut parser = Parser {
            rest: kept,
            depth: 0,
            atoms: 0,
            diagnostics: Vec::new(),
        };
        if kept.len() < text.len() {
            parser.report(DiagnosticKind::TooLong, "");
        }
        let expr = parser.conjunction();
        Self {
            expr,
            diagnostics: parser.diagnostics,
        }
    }
}

struct Parser<'a> {
    rest: &'a str,
    depth: usize,
    atoms: usize,
    diagnostics: Vec<Diagnostic>,
}

/// Where a word stops.
fn ends_word(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | '"')
}

impl Parser<'_> {
    fn report(&mut self, kind: DiagnosticKind, text: &str) {
        self.diagnostics.push(Diagnostic {
            kind,
            text: text.to_owned(),
        });
    }

    fn skip_spaces(&mut self) {
        self.rest = self.rest.trim_start();
    }

    /// Take `operator` when it stands alone.
    fn operator(&mut self, operator: &str) -> bool {
        self.skip_spaces();
        match self.rest.strip_prefix(operator) {
            Some(after) if after.chars().next().is_none_or(ends_word) => {
                self.rest = after;
                true
            }
            _ => false,
        }
    }

    /// Up to the end of the text or of the group.
    fn conjunction(&mut self) -> Option<Expr> {
        let mut all = Vec::new();
        loop {
            while self.operator("AND") {
                let before_end = self.rest.trim_start();
                if all.is_empty() || before_end.is_empty() || before_end.starts_with(')') {
                    self.report(DiagnosticKind::DanglingOperator, "AND");
                }
            }
            self.skip_spaces();
            if self.rest.starts_with(')') {
                if self.depth > 0 {
                    break;
                }
                self.rest = &self.rest[1..];
                self.report(DiagnosticKind::UnmatchedParenthesis, ")");
                continue;
            }
            if self.rest.is_empty() {
                break;
            }
            all.extend(self.disjunction());
        }
        Expr::and(all)
    }

    fn disjunction(&mut self) -> Option<Expr> {
        let mut any = Vec::new();
        loop {
            while self.operator("OR") {
                self.report(DiagnosticKind::DanglingOperator, "OR");
            }
            self.skip_spaces();
            if !self.rest.is_empty() && !self.rest.starts_with(')') {
                any.extend(self.unary());
            }
            if !self.operator("OR") {
                break;
            }
            self.skip_spaces();
            if self.rest.is_empty() || self.rest.starts_with(')') {
                self.report(DiagnosticKind::DanglingOperator, "OR");
                break;
            }
        }
        Expr::or(any)
    }

    fn unary(&mut self) -> Option<Expr> {
        if let Some(after) = self.rest.strip_prefix('-')
            && after
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace() && c != ')')
        {
            self.rest = after;
            return self.group_or_atom().map(|of| Expr::Not(Box::new(of)));
        }
        self.group_or_atom()
    }

    fn group_or_atom(&mut self) -> Option<Expr> {
        let Some(inside) = self.rest.strip_prefix('(') else {
            let before = self.rest;
            let atom = self.atom()?;
            if self.atoms == MAX_TERMS {
                let text = &before[..before.len() - self.rest.len()];
                self.report(DiagnosticKind::TooMany, text);
                return None;
            }
            self.atoms += 1;
            return Some(Expr::Atom(atom));
        };
        self.rest = inside;
        self.depth += 1;
        // Dropped whole: without its parentheses alone it would mean something else.
        let of = if self.depth > MAX_DEPTH {
            self.skip_group();
            self.report(DiagnosticKind::TooDeep, "(");
            None
        } else {
            self.conjunction()
        };
        self.depth -= 1;
        match self.rest.strip_prefix(')') {
            Some(after) => self.rest = after,
            None => self.report(DiagnosticKind::UnmatchedParenthesis, "("),
        }
        of
    }

    /// Move to the parenthesis that closes the group just opened, or to the end.
    fn skip_group(&mut self) {
        let mut open = 1;
        while let Some(c) = self.rest.chars().next() {
            match c {
                '"' => {
                    self.value();
                    continue;
                }
                '(' => open += 1,
                ')' => open -= 1,
                _ => {}
            }
            if open == 0 {
                return;
            }
            self.rest = &self.rest[c.len_utf8()..];
        }
    }

    fn atom(&mut self) -> Option<Atom> {
        for (sign, make) in [
            ('@', Atom::Mention as fn(String) -> Atom),
            ('#', Atom::Label),
        ] {
            if let Some(after) = self.rest.strip_prefix(sign)
                && after
                    .chars()
                    .next()
                    .is_some_and(|c| c == '"' || !ends_word(c))
            {
                self.rest = after;
                return self.value().map(make);
            }
        }
        if self.rest.starts_with('"') {
            return self.value().map(Atom::Text);
        }
        let end = self.rest.find(ends_word).unwrap_or(self.rest.len());
        let word = &self.rest[..end];
        let key = word
            .split_once(':')
            .map(|(key, _)| key)
            .filter(|key| !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphabetic()));
        let Some(key) = key else {
            self.rest = &self.rest[end..];
            return Some(Atom::Text(word.to_owned()));
        };
        let source = self.rest;
        self.rest = &self.rest[key.len() + 1..];
        let quoted = self.rest.starts_with('"');
        let value = if self
            .rest
            .chars()
            .next()
            .is_some_and(|c| c == '"' || !ends_word(c))
        {
            self.value()
        } else {
            None
        };
        let written = &source[..source.len() - self.rest.len()];
        match self.qualified(key, value.as_deref()) {
            Ok(atom) => Some(atom),
            Err(kind) => {
                // `https://…` and `12:30` are not mistaken filters worth a remark.
                if !(kind == DiagnosticKind::UnknownKey && value.as_deref().is_none_or(is_path)) {
                    self.report(kind, written);
                }
                let text = match (&value, quoted) {
                    (Some(value), true) => format!("{key}:{value}"),
                    _ => written.trim_end().to_owned(),
                };
                Some(Atom::Text(text))
            }
        }
    }

    fn qualified(&self, key: &str, value: Option<&str>) -> Result<Atom, DiagnosticKind> {
        if !is_key(key) {
            return Err(DiagnosticKind::UnknownKey);
        }
        let value = value.ok_or(DiagnosticKind::BadValue)?;
        if let Some((_, make)) = TEXT_KEYS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
        {
            return Ok(make(value.to_owned()));
        }
        if let Some((_, make)) = DATE_KEYS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
        {
            return Period::parse(value)
                .map(make)
                .ok_or(if value.contains('/') {
                    DiagnosticKind::AmbiguousDate
                } else {
                    DiagnosticKind::BadValue
                });
        }
        let read = if let Some((_, make)) = NUMBER_KEYS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
        {
            Comparison::parse(value).map(make)
        } else if key.eq_ignore_ascii_case("has") {
            Feature::parse(value).map(Atom::Has)
        } else {
            State::parse(value).map(Atom::Is)
        };
        read.ok_or(DiagnosticKind::BadValue)
    }

    /// A word or a phrase, trimmed. `None` when nothing is left.
    fn value(&mut self) -> Option<String> {
        let Some(inside) = self.rest.strip_prefix('"') else {
            let end = self.rest.find(ends_word).unwrap_or(self.rest.len());
            let (word, rest) = self.rest.split_at(end);
            self.rest = rest;
            return Some(word.to_owned());
        };
        let mut text = String::new();
        let mut chars = inside.char_indices().peekable();
        loop {
            match chars.next() {
                None => {
                    self.report(DiagnosticKind::UnclosedQuote, "\"");
                    self.rest = "";
                    break;
                }
                Some((at, '"')) => {
                    self.rest = &inside[at + 1..];
                    break;
                }
                Some((_, '\\')) => match chars.next_if(|(_, c)| matches!(c, '"' | '\\')) {
                    Some((_, escaped)) => text.push(escaped),
                    None => text.push('\\'),
                },
                Some((_, c)) => text.push(c),
            }
        }
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
}

/// Whether the part after a colon belongs to a web address.
fn is_path(value: &str) -> bool {
    value.starts_with("//")
}

impl Expr {
    /// Every one of `of`, flattened. `None` for none.
    #[must_use]
    pub fn and(of: Vec<Self>) -> Option<Self> {
        Self::joined(of, Self::And, |e| match e {
            Self::And(of) => Ok(of),
            other => Err(other),
        })
    }

    /// Any one of `of`, flattened. `None` for none.
    #[must_use]
    pub fn or(of: Vec<Self>) -> Option<Self> {
        Self::joined(of, Self::Or, |e| match e {
            Self::Or(of) => Ok(of),
            other => Err(other),
        })
    }

    fn joined(
        of: Vec<Self>,
        join: fn(Vec<Self>) -> Self,
        same: fn(Self) -> Result<Vec<Self>, Self>,
    ) -> Option<Self> {
        let mut flat: Vec<Self> = Vec::with_capacity(of.len());
        for child in of {
            match same(child) {
                Ok(children) => flat.extend(children),
                Err(child) => flat.push(child),
            }
        }
        if flat.len() > 1 {
            Some(join(flat))
        } else {
            flat.pop()
        }
    }

    /// Whether some condition in it is `is:hidden`.
    #[must_use]
    pub fn asks_for_hidden(&self) -> bool {
        match self {
            Self::And(of) | Self::Or(of) => of.iter().any(Self::asks_for_hidden),
            Self::Not(of) => of.asks_for_hidden(),
            Self::Atom(atom) => *atom == Atom::Is(State::Hidden),
        }
    }
}

/// The canonical text (C2).
impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.expr.as_ref().map_or(Ok(()), |expr| expr.fmt(f))
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |f: &mut fmt::Formatter<'_>, of: &[Self], between: &str| {
            for (i, child) in of.iter().enumerate() {
                if i > 0 {
                    f.write_str(between)?;
                }
                match child {
                    Self::And(_) => write!(f, "({child})")?,
                    child => child.fmt(f)?,
                }
            }
            Ok(())
        };
        match self {
            Self::And(of) => list(f, of, " "),
            Self::Or(of) => list(f, of, " OR "),
            Self::Not(of) => match &**of {
                Self::Atom(atom) => write!(f, "-{atom}"),
                group => write!(f, "-({group})"),
            },
            Self::Atom(atom) => atom.fmt(f),
        }
    }
}

impl fmt::Display for Atom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let named = |f: &mut fmt::Formatter<'_>, sign: &str, name: &str| {
            f.write_str(sign)?;
            text(f, name, name.contains(ends_word))
        };
        match self {
            Self::Text(word) => {
                let read_otherwise = word.starts_with(['-', '@', '#'])
                    || matches!(word.as_str(), "AND" | "OR")
                    || word.split_once(':').is_some_and(|(key, _)| is_key(key));
                text(f, word, read_otherwise || word.contains(ends_word))
            }
            Self::Mention(name) => named(f, "@", name),
            Self::Label(name) => named(f, "#", name),
            Self::Person(name) => named(f, "person:", name),
            Self::Album(name) => named(f, "album:", name),
            Self::From(name) => named(f, "from:", name),
            Self::Camera(name) => named(f, "camera:", name),
            Self::Lens(name) => named(f, "lens:", name),
            Self::Near(name) => named(f, "near:", name),
            Self::Before(period) => write!(f, "before:{period}"),
            Self::After(period) => write!(f, "after:{period}"),
            Self::On(period) => write!(f, "on:{period}"),
            Self::Has(feature) => write!(f, "has:{}", feature.as_str()),
            Self::Is(state) => write!(f, "is:{}", state.as_str()),
            Self::Rating(number) => write!(f, "rating:{number}"),
            Self::Iso(number) => write!(f, "iso:{number}"),
        }
    }
}

fn text(f: &mut fmt::Formatter<'_>, text: &str, quote: bool) -> fmt::Result {
    if !quote {
        return f.write_str(text);
    }
    f.write_char('"')?;
    for c in text.chars() {
        if matches!(c, '"' | '\\') {
            f.write_char('\\')?;
        }
        f.write_char(c)?;
    }
    f.write_char('"')
}

#[cfg(test)]
mod tests;
