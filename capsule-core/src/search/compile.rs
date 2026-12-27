//! A query to the predicate that runs it (SSoT: [Search], rules B1 to B3, P1 and P2).
//!
//! Whatever only this device knows, the names it holds and where a place is, is resolved here
//! through [`Names`] and frozen into the predicate. So a predicate that is kept returns what the
//! live search returned.
//!
//! [Search]: https://docs/design/search/

use serde::Serialize;
use uuid::Uuid;

use super::query::{Atom, Comparison, Diagnostic, DiagnosticKind, Expr, Feature, Query, State};
use crate::sidecar::predicate::{
    Is, MediaKind, Moment, NumberMatch, OneOf, Presence, RAW, SetMatch, Term, TextMatch, TimeMatch,
};
use crate::sidecar::{CullFlag, GpsTerm, MediaSubtype, Predicate};

/// What a name in the index names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NameKind {
    /// A label at any level.
    Label,
    /// A country, region or city.
    Place,
    /// An album.
    Album,
    /// A camera.
    Camera,
    /// A lens.
    Lens,
}

/// What a word or phrase resolves to on this device.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resolution {
    /// Whether any name or caption contains it.
    pub known: bool,
    /// The albums whose name contains it.
    pub albums: Vec<Uuid>,
    /// Where the places of that name are.
    pub places: Vec<GpsTerm>,
}

/// The names one device holds. Every lookup compares after [`fold`](super::fold()).
pub trait Names {
    /// What `text` is part of.
    fn word(&self, text: &str) -> Resolution;
    /// The albums called exactly `name`.
    fn albums(&self, name: &str) -> Vec<Uuid>;
    /// The devices called exactly `name`.
    fn devices(&self, name: &str) -> Vec<Uuid>;
    /// Whether some asset has the label.
    fn has_label(&self, name: &str) -> bool;
    /// Where the place `name` is.
    fn place(&self, name: &str) -> Option<GpsTerm>;
    /// The name closest to `text` among `kinds`, or among all of them when there are none.
    fn nearest(&self, text: &str, kinds: &[NameKind]) -> Option<String>;
}

/// A compiled query.
#[derive(Debug, Clone, PartialEq)]
pub struct Compiled {
    /// What runs, and what a saved search keeps.
    pub predicate: Predicate,
    /// What did not resolve, or did not fit.
    pub diagnostics: Vec<Diagnostic>,
    /// The words and phrases outside a `-`, which results are ranked by.
    pub words: Vec<Word>,
}

/// A word of free text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Word {
    /// As typed.
    pub text: String,
    /// The name it was read as, when nothing contains the word itself.
    pub read_as: Option<String>,
}

/// Compile `query` against `names`. `gated` is whether the Hidden view's gate was passed; without
/// it a query with `is:hidden` compiles to a predicate that matches nothing.
#[must_use]
pub fn compile(query: &Query, names: &dyn Names, gated: bool) -> Compiled {
    let mut compiler = Compiler {
        names,
        diagnostics: Vec::new(),
        words: Vec::new(),
    };
    let Some(expr) = &query.expr else {
        return compiler.done(Predicate::All(Vec::new()));
    };
    if !gated && expr.asks_for_hidden() {
        compiler.report(DiagnosticKind::HiddenElsewhere, &Atom::Is(State::Hidden));
        return compiler.done(nothing());
    }
    let predicate = match expr {
        // Child by child, so that what does not fit is left out and the rest still runs.
        Expr::And(of) => compiler.fitting(of, Predicate::All),
        Expr::Or(of) => compiler.fitting(of, Predicate::Any),
        one => compiler.fitting(std::slice::from_ref(one), Predicate::All),
    };
    compiler.done(predicate)
}

fn nothing() -> Predicate {
    Predicate::Any(Vec::new())
}

fn times(of: TimeMatch) -> Predicate {
    Predicate::Term(Term::CaptureTime(of))
}

fn kind(of: OneOf<MediaKind>) -> Predicate {
    Predicate::Term(Term::MediaKind(of))
}

struct Compiler<'a> {
    names: &'a dyn Names,
    diagnostics: Vec<Diagnostic>,
    words: Vec<Word>,
}

impl Compiler<'_> {
    fn done(self, predicate: Predicate) -> Compiled {
        Compiled {
            predicate,
            diagnostics: self.diagnostics,
            words: self.words,
        }
    }

    fn report(&mut self, kind: DiagnosticKind, about: &dyn std::fmt::Display) {
        self.diagnostics.push(Diagnostic {
            kind,
            text: about.to_string(),
        });
    }

    fn fitting(&mut self, of: &[Expr], join: fn(Vec<Predicate>) -> Predicate) -> Predicate {
        let mut kept = Vec::with_capacity(of.len());
        for expr in of {
            let words = self.words.len();
            kept.push(self.expr(expr, true));
            if join(kept.clone()).validate().is_err() {
                kept.pop();
                self.words.truncate(words);
                self.report(DiagnosticKind::TooMany, expr);
            }
        }
        match kept.len() {
            1 => kept.remove(0),
            // Everything was too large: an empty `All` would match the whole library.
            0 => nothing(),
            _ => join(kept),
        }
    }

    fn expr(&mut self, expr: &Expr, ranks: bool) -> Predicate {
        match expr {
            Expr::And(of) => Predicate::All(of.iter().map(|e| self.expr(e, ranks)).collect()),
            Expr::Or(of) => Predicate::Any(of.iter().map(|e| self.expr(e, ranks)).collect()),
            Expr::Not(of) => Predicate::Not(Box::new(self.expr(of, false))),
            Expr::Atom(atom) => self.atom(atom, ranks),
        }
    }

    fn atom(&mut self, atom: &Atom, ranks: bool) -> Predicate {
        let moment = |local| Moment::local(local);
        match atom {
            Atom::Text(text) => self.text(text, ranks),
            Atom::Mention(name) => {
                if self.names.has_label(name) {
                    return label(name);
                }
                self.unresolved(atom, name, &[NameKind::Label])
            }
            Atom::Label(name) => {
                if !self.names.has_label(name) {
                    self.unresolved(atom, name, &[NameKind::Label]);
                }
                label(name)
            }
            Atom::Person(_) => {
                self.report(DiagnosticKind::NoPeople, atom);
                nothing()
            }
            Atom::Album(name) => {
                let albums = self.names.albums(name);
                if albums.is_empty() {
                    return self.unresolved(atom, name, &[NameKind::Album]);
                }
                Predicate::Term(Term::Album(one_or_any(albums)))
            }
            Atom::From(name) => {
                let camera = Predicate::Term(Term::Camera(TextMatch::Matches(name.clone())));
                let devices = self.names.devices(name);
                if devices.is_empty() {
                    return camera;
                }
                let device = Predicate::Term(Term::Device(one_or_any(devices)));
                Predicate::Any(vec![camera, device])
            }
            Atom::Camera(name) => Predicate::Term(Term::Camera(TextMatch::Matches(name.clone()))),
            Atom::Lens(name) => Predicate::Term(Term::Lens(TextMatch::Matches(name.clone()))),
            Atom::Near(name) => match self.names.place(name) {
                Some(place) => Predicate::Term(Term::Gps(place)),
                None => self.unresolved(atom, name, &[NameKind::Place]),
            },
            Atom::Before(period) => times(TimeMatch::Before(moment(period.start()))),
            Atom::After(period) => times(TimeMatch::After(moment(period.end()))),
            Atom::On(period) => times(TimeMatch::InRange(
                moment(period.start()),
                moment(period.end()),
            )),
            Atom::Has(feature) => match feature {
                Feature::Location => Predicate::Term(Term::Gps(GpsTerm::Exists(true))),
                Feature::Caption => Predicate::Term(Term::Has(Presence::Caption(true))),
                Feature::Label => Predicate::Term(Term::Has(Presence::TagsUser(true))),
                Feature::Video => kind(OneOf::In(vec![MediaKind::Video, MediaKind::Live])),
            },
            Atom::Is(state) => match state {
                State::Favorite => Predicate::Term(Term::Rating(NumberMatch::Eq(5))),
                State::Pick => Predicate::Term(Term::Cull(Is::Is(CullFlag::Pick))),
                State::Neutral => Predicate::Term(Term::Cull(Is::Is(CullFlag::Neutral))),
                State::Reject => Predicate::Term(Term::Cull(Is::Is(CullFlag::Reject))),
                State::Raw => Predicate::Term(Term::ContentType(OneOf::Eq(RAW.to_owned()))),
                State::Photo => kind(OneOf::Eq(MediaKind::Photo)),
                State::Video => kind(OneOf::Eq(MediaKind::Video)),
                State::Live => kind(OneOf::Eq(MediaKind::Live)),
                State::Screenshot => {
                    Predicate::Term(Term::MediaSubtype(OneOf::Eq(MediaSubtype::Screenshot)))
                }
                State::Hidden => Predicate::Term(Term::Hidden(Is::Is(true))),
            },
            Atom::Rating(number) => number_term(*number, Term::Rating),
            Atom::Iso(number) => number_term(*number, Term::Iso),
        }
    }

    /// Report that nothing is called `name`, with the closest name that is.
    fn unresolved(&mut self, atom: &Atom, name: &str, kinds: &[NameKind]) -> Predicate {
        let suggestion = self.names.nearest(name, kinds);
        self.report(DiagnosticKind::Unresolved { suggestion }, atom);
        nothing()
    }

    /// Any name, caption or place that contains `text`; the closest name when none does (B3).
    fn text(&mut self, text: &str, ranks: bool) -> Predicate {
        let mut found = self.names.word(text);
        let read_as = if found.known {
            None
        } else {
            self.names.nearest(text, &[])
        };
        if let Some(name) = &read_as {
            found = self.names.word(name);
        }
        let wanted = read_as.as_deref().unwrap_or(text);
        let matches = || TextMatch::Matches(wanted.to_owned());
        let mut any = vec![
            Predicate::Term(Term::Text(matches())),
            Predicate::Term(Term::Camera(matches())),
            Predicate::Term(Term::Lens(matches())),
        ];
        if !found.albums.is_empty() {
            any.push(Predicate::Term(Term::Album(one_or_any(found.albums))));
        }
        any.extend(
            found
                .places
                .into_iter()
                .map(|place| Predicate::Term(Term::Gps(place))),
        );
        if ranks {
            self.words.push(Word {
                text: text.to_owned(),
                read_as,
            });
        }
        Predicate::Any(any)
    }
}

fn label(name: &str) -> Predicate {
    Predicate::Term(Term::Labels(SetMatch::Contains(name.to_owned())))
}

fn one_or_any<T>(mut of: Vec<T>) -> SetMatch<T> {
    if of.len() == 1 {
        SetMatch::Contains(of.remove(0))
    } else {
        SetMatch::ContainsAny(of)
    }
}

fn number_term(number: Comparison, term: fn(NumberMatch) -> Term) -> Predicate {
    let of = match number {
        Comparison::Eq(n) => Some(NumberMatch::Eq(n)),
        Comparison::Gte(n) => Some(NumberMatch::Gte(n)),
        Comparison::Lte(n) => Some(NumberMatch::Lte(n)),
        Comparison::Gt(n) => n.checked_add(1).map(NumberMatch::Gte),
        Comparison::Lt(n) => n.checked_sub(1).map(NumberMatch::Lte),
    };
    of.map_or_else(nothing, |of| Predicate::Term(term(of)))
}

#[cfg(test)]
mod tests;
