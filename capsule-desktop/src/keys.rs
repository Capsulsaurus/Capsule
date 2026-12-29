//! The keys of the culling pass, in one table: what a key press is matched against, and what the
//! window of keyboard shortcuts lists. They are the keys of the other clients, with stars and undo.

use capsule_app::pass::Verb;

/// Each verb and its key, as GTK writes one, in the order a pass uses them. The sweep is behind Ctrl
/// because it alone destroys, and a bare key would be one slip away from it.
pub const KEYS: [(&str, Verb); Verb::ALL.len()] = [
    ("Right", Verb::Next),
    ("Left", Verb::Previous),
    ("p", Verb::Pick),
    ("u", Verb::Neutral),
    ("x", Verb::Reject),
    ("1", Verb::Stars(1)),
    ("2", Verb::Stars(2)),
    ("3", Verb::Stars(3)),
    ("4", Verb::Stars(4)),
    ("5", Verb::Stars(5)),
    ("0", Verb::Stars(0)),
    ("e", Verb::ExpandStack),
    ("c", Verb::CollapseStack),
    ("<Control>z", Verb::Undo),
    ("<Control>BackSpace", Verb::Sweep),
];

/// The key of `verb` where the language is written from right to left: the arrows point the way the
/// list goes.
#[must_use]
pub fn towards(key: &'static str, is_right_to_left: bool) -> &'static str {
    match key {
        "Right" if is_right_to_left => "Left",
        "Left" if is_right_to_left => "Right",
        key => key,
    }
}

/// Whether holding the key down does `verb` again. Only a step is repeated: a verdict goes on, so a
/// key held a moment too long would give it to photos that nobody looked at.
#[must_use]
pub fn repeats(verb: Verb) -> bool {
    matches!(verb, Verb::Next | Verb::Previous)
}

#[cfg(test)]
mod tests;
