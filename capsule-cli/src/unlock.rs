//! What opens a library in this run: its passphrase, or what the key store of the computer has for it
//! (design/cryptography/keys § A Library Remembered on a Computer). Also `capsule library remember`,
//! `forget` and `remembered`, which say what the key store has, `capsule library recent`, which says what
//! the app opened, and the one check in front of the hidden photos and the trash.

use std::io;
use std::path::{Path, PathBuf};

use capsule_app::open::Credential;
use capsule_app::recent::{Place, Recent};
use capsule_app::remember::{
    self, COST, Item, KeyStore, NotOpened, NotRemembered, Notes, Remembered,
};
use capsule_core::crypto::CryptoError;
use capsule_core::crypto::pwkdf::UnlockKey;
use capsule_library::library::{GatedView, LocalAuthError, LocalAuthGate};
use capsule_library::lifecycle::{LifecycleError, Workspace};
use colored::Colorize as _;
use eyre::Result;
use jiff::ZonedDateTime;
use serde::Serialize;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::failure::{Kind, of_kind, usage};
use crate::output::{Done, finish, say, tell};
use crate::{ask, describe_open_error, failed, open_as_it_is, warn_unanchored};

/// The person at the terminal, if there is one.
trait Person {
    /// Whether a question can be put to them.
    fn is_there(&self) -> bool;
    fn say(&mut self, line: &str);
    fn agrees(&mut self, question: &str) -> Result<bool>;
    /// The passphrase of the library at `library`, from stdin with `stdin`.
    fn passphrase(&mut self, library: &Path, stdin: bool) -> Result<Zeroizing<String>>;
}

struct Terminal;

impl Person for Terminal {
    fn is_there(&self) -> bool {
        ask::can_ask()
    }

    fn say(&mut self, line: &str) {
        tell(line);
    }

    fn agrees(&mut self, question: &str) -> Result<bool> {
        ask::agrees(question)
    }

    fn passphrase(&mut self, library: &Path, stdin: bool) -> Result<Zeroizing<String>> {
        ask::library_passphrase(library, stdin)
    }
}

/// The key store of this computer, whether it may ask the person to unlock it, and the notes about it.
struct Keys {
    store: Option<Box<dyn KeyStore>>,
    asks: bool,
    notes: Notes,
}

impl Keys {
    fn of_this_computer() -> Self {
        let is_set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        Self {
            store: remember::system(),
            asks: ask::can_ask() && on_own_screen(&is_set),
            notes: Notes::of_this_user(),
        }
    }

    fn remembered(&self) -> Option<Remembered<'_>> {
        let store = self.store.as_deref()?;
        Some(Remembered::new(store, self.asks, &self.notes))
    }

    fn or_refused(&self) -> Result<Remembered<'_>> {
        self.remembered().ok_or_else(|| {
            of_kind(
                Kind::Failed,
                "Capsule can't use the key store of this system yet, so it remembers no library.",
            )
        })
    }
}

/// Whether the question of the key store would come up where the person is: on a desktop, and not on
/// one that somebody else sits at while this runs over a remote login.
fn on_own_screen(is_set: &dyn Fn(&str) -> bool) -> bool {
    let is_remote = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(is_set);
    !is_remote && ["WAYLAND_DISPLAY", "DISPLAY"].into_iter().any(is_set)
}

/// What opens a library, and where it came from.
pub(crate) enum Unlock {
    Passphrase {
        passphrase: Zeroizing<String>,
        /// Whether the key store has a key that does not fit, which a new one may replace.
        is_outdated: bool,
    },
    Key(UnlockKey),
}

impl Unlock {
    pub(crate) fn credential(&self) -> Credential<'_> {
        match self {
            Self::Passphrase { passphrase, .. } => Credential::Passphrase(passphrase),
            Self::Key(key) => Credential::Key(key),
        }
    }
}

/// What opens the library at `library`: the line of stdin with `stdin`, else what this computer
/// remembers, else what the person types.
///
/// # Errors
///
/// No passphrase could be read. Whether it is the right one, opening says.
pub(crate) fn unlock(library: &Path, stdin: bool) -> Result<Unlock> {
    unlock_from(library, stdin, &Keys::of_this_computer(), &mut Terminal)
}

fn unlock_from(
    library: &Path,
    stdin: bool,
    keys: &Keys,
    person: &mut dyn Person,
) -> Result<Unlock> {
    let mut is_outdated = false;
    // A library that cannot be told apart is not looked for. Opening it says what is wrong with it.
    if !stdin
        && let Some(remembered) = keys.remembered()
        && let Ok(Some(id)) = Workspace::library_id(library)
        && let Ok(found) = remembered.key(id, |key| Workspace::key_fits(library, key))
    {
        match found {
            Ok(key) => return Ok(Unlock::Key(key)),
            Err(why) => {
                is_outdated = why == NotOpened::DoesNotFit;
                if let Some(line) =
                    reason(&why, library, remembered.is_noted(id), person.is_there())
                {
                    person.say(&line);
                }
            }
        }
    }
    let passphrase = person.passphrase(library, stdin)?;
    Ok(Unlock::Passphrase {
        passphrase,
        is_outdated,
    })
}

/// What is said before the passphrase is asked for. Of a library that is not remembered, a person
/// learns that it can be. That the key store does not answer concerns only who let it remember this
/// library, which is what `is_noted` tells. For the others it is in the log.
fn reason(why: &NotOpened, library: &Path, is_noted: bool, is_there: bool) -> Option<String> {
    match why {
        NotOpened::NotRemembered => is_there.then(|| {
            format!(
                "`capsule library remember --library {}` lets this computer open it without the \
                 passphrase.",
                library.display()
            )
        }),
        NotOpened::DoesNotFit => Some(
            "What this computer remembers does not open this library any more, so its passphrase is \
             needed."
                .to_owned(),
        ),
        NotOpened::KeyStore(why) => is_noted.then(|| {
            format!(
                "This computer remembers this library, but can't open it now: {why}. Its passphrase \
                 is needed."
            )
        }),
    }
}

/// Offer to replace what this computer remembers of the library that `unlock` opened as `ws`, when that
/// did not open it. Nothing is offered to a caller that reads JSON.
pub(crate) fn offer_to_replace(ws: &Workspace, unlock: &Unlock) {
    let is_json = crate::cli::wants_json(std::env::args_os());
    let keys = Keys::of_this_computer();
    if let Err(error) = replace_if_wanted(ws, unlock, is_json, &keys, &mut Terminal) {
        tell(error.to_string().yellow());
    }
}

fn replace_if_wanted(
    ws: &Workspace,
    unlock: &Unlock,
    is_json: bool,
    keys: &Keys,
    person: &mut dyn Person,
) -> Result<()> {
    let Unlock::Passphrase {
        passphrase,
        is_outdated: true,
    } = unlock
    else {
        return Ok(());
    };
    let Some(remembered) = keys.remembered() else {
        return Ok(());
    };
    if is_json || !person.is_there() {
        return Ok(());
    }
    if person.agrees("Replace it, so that this computer opens the library again?")? {
        let key = Workspace::unlock_key(ws.root(), passphrase.as_bytes())?;
        keep(&remembered, ws, &key).map_err(not_kept)?;
        person.say("This computer remembers the library.");
    }
    Ok(())
}

fn keep(remembered: &Remembered<'_>, ws: &Workspace, key: &UnlockKey) -> Result<(), NotRemembered> {
    let today = ZonedDateTime::now().date();
    remembered.remember(ws.device_id(), ws.library_name(), key, today)
}

/// That the person typed the passphrase in this run or sent it: the fresh credential a gated view asks
/// for (design/local-gallery, SR1). Only [`Gate::open`] makes one.
pub(crate) struct Fresh(());

impl LocalAuthGate for Fresh {
    fn authenticate(&self, _: GatedView) -> Result<(), LocalAuthError> {
        Ok(())
    }
}

/// The one check in front of the hidden photos and the trash. What the computer remembers does not pass
/// it.
pub(crate) struct Gate {
    is_passed: bool,
}

impl Gate {
    /// Whether the passphrase was given in this run, so that [`open`](Self::open) asks nobody.
    pub(crate) fn is_passed(&self) -> bool {
        self.is_passed
    }

    /// The gate of a library that `unlock` opened.
    pub(crate) fn of(unlock: &Unlock) -> Self {
        Self {
            is_passed: matches!(unlock, Unlock::Passphrase { .. }),
        }
    }

    /// Go through to the hidden photos or the trash of `ws`. It asks for the passphrase when none was
    /// given in this run.
    ///
    /// # Errors
    ///
    /// Nobody can be asked, or the passphrase is not the library's.
    pub(crate) fn open(&self, ws: &Workspace) -> Result<Fresh> {
        self.open_for(ws, &mut Terminal)
    }

    fn open_for(&self, ws: &Workspace, person: &mut dyn Person) -> Result<Fresh> {
        if self.is_passed {
            return Ok(Fresh(()));
        }
        if !person.is_there() {
            tracing::info!("a gated view is refused: there is no terminal");
            return Err(usage(
                "Hidden photos and the trash need the library's passphrase, also where this computer \
                 remembers the library, and there is no terminal to ask at. Give it with \
                 --passphrase-stdin.",
            ));
        }
        person.say("Hidden photos and the trash need the library's passphrase.");
        let passphrase = person.passphrase(ws.root(), false)?;
        unlock_key(ws.root(), &passphrase)?;
        tracing::info!("a gated view is opened with the passphrase");
        Ok(Fresh(()))
    }
}

/// The key `passphrase` makes for the library at `library`.
fn unlock_key(library: &Path, passphrase: &str) -> Result<UnlockKey> {
    Workspace::unlock_key(library, passphrase.as_bytes()).map_err(|error| match &error {
        LifecycleError::Crypto(CryptoError::Auth(_)) => {
            usage("The passphrase does not open this library.")
        }
        _ => failed(&error, describe_open_error(&error)),
    })
}

/// What `capsule library remember --json` prints.
#[derive(Debug, Serialize)]
struct Kept {
    library_id: Uuid,
    name: String,
}

/// Run `capsule library remember`.
pub(crate) fn remember(library: &Path, stdin: bool, json: bool) -> Result<()> {
    let keys = Keys::of_this_computer();
    let kept = remember_with(library, stdin, &keys, &mut Terminal)?;
    finish(json, &Done(&kept), |_| {
        say(format!("This computer remembers the library '{}'.", kept.name).green());
        say(format_args!(
            "`capsule library forget --library {}` ends that.",
            library.display()
        ));
    })
}

fn remember_with(
    library: &Path,
    stdin: bool,
    keys: &Keys,
    person: &mut dyn Person,
) -> Result<Kept> {
    let remembered = keys.or_refused()?;
    let id = library_id(library)?;
    // Before the passphrase is typed for nothing.
    remembered
        .can_be_asked(id)
        .map_err(|why| not_kept(NotRemembered::Nothing(why)))?;
    if !stdin {
        person.say(COST);
    }
    let key = unlock_key(library, &person.passphrase(library, stdin)?)?;
    let ws = open_as_it_is(library, Credential::Key(&key))
        .map_err(|error| failed(&error, describe_open_error(&error)))?;
    warn_unanchored(&ws);
    keep(&remembered, &ws, &key).map_err(not_kept)?;
    Ok(Kept {
        library_id: id,
        name: ws.library_name().to_owned(),
    })
}

/// Do what `capsule library remember` does for a person who types `passphrase`, on a computer with
/// `store` and `notes`: how the tests of another client come to a library that the CLI remembered.
///
/// # Errors
///
/// Those of the command.
#[cfg(feature = "test-support")]
pub fn remember_as_typed(
    library: &Path,
    passphrase: &str,
    store: Box<dyn KeyStore>,
    notes: Notes,
) -> Result<Uuid> {
    struct Typist<'a>(&'a str);

    impl Person for Typist<'_> {
        fn is_there(&self) -> bool {
            true
        }

        fn say(&mut self, _: &str) {}

        fn agrees(&mut self, _: &str) -> Result<bool> {
            Ok(false)
        }

        fn passphrase(&mut self, _: &Path, _: bool) -> Result<Zeroizing<String>> {
            Ok(Zeroizing::new(self.0.to_owned()))
        }
    }

    let keys = Keys {
        store: Some(store),
        asks: true,
        notes,
    };
    remember_with(library, false, &keys, &mut Typist(passphrase)).map(|kept| kept.library_id)
}

fn not_kept(why: NotRemembered) -> eyre::Report {
    let message = match why {
        NotRemembered::Nothing(why) => format!("This computer can't remember the library: {why}."),
        NotRemembered::Unsure(why) => format!(
            "This computer may remember the library now, but not all went well: {why}. `capsule \
             library forget` ends that."
        ),
    };
    of_kind(Kind::Failed, message)
}

/// The id of the library at `library`, which must have been used.
fn library_id(library: &Path) -> Result<Uuid> {
    match Workspace::library_id(library) {
        Ok(Some(id)) => Ok(id),
        Ok(None) if library.join(".library").is_dir() => Err(usage(
            "This library has no passphrase yet. The first command that opens it, such as `capsule \
             library list`, has you choose one.",
        )),
        Ok(None) => Err(usage(format!(
            "There is no Capsule library at {}.",
            library.display()
        ))),
        Err(error) => Err(failed(&error, describe_open_error(&error))),
    }
}

/// What `capsule library forget --json` prints.
#[derive(Debug, Serialize)]
struct Forgotten {
    library_id: Uuid,
    /// Whether the computer had remembered it.
    was_remembered: bool,
}

/// Which library to forget.
pub(crate) enum Which<'a> {
    At(&'a Path),
    Id(Uuid),
}

/// Run `capsule library forget`.
pub(crate) fn forget(which: Which<'_>, json: bool) -> Result<()> {
    let done = forget_with(&which, &Keys::of_this_computer())?;
    finish(json, &Done(&done), |_| {
        if done.was_remembered {
            say("This computer has forgotten the library.".green());
        } else {
            say("This computer did not remember that library.");
        }
    })
}

fn forget_with(which: &Which<'_>, keys: &Keys) -> Result<Forgotten> {
    let remembered = keys.or_refused()?;
    let library_id = match which {
        Which::Id(id) => *id,
        Which::At(library) => library_id(library)?,
    };
    let items = remembered.forget(library_id).map_err(|why| {
        of_kind(
            Kind::Failed,
            format!("This computer may still remember the library: {why}."),
        )
    })?;
    Ok(Forgotten {
        library_id,
        was_remembered: items > 0,
    })
}

/// What `capsule library remembered --json` prints.
#[derive(Debug, Serialize)]
struct Listing {
    libraries: Vec<Item>,
}

/// Run `capsule library remembered`.
pub(crate) fn list(json: bool) -> Result<()> {
    let libraries = list_with(&Keys::of_this_computer())?;
    finish(json, &Done(&libraries), |_| {
        for item in &libraries.libraries {
            say(line_of(item));
        }
        if libraries.libraries.is_empty() {
            say("This computer remembers no library.");
        } else {
            say("`capsule library forget --id ID` ends that for one of them.");
        }
    })
}

fn list_with(keys: &Keys) -> Result<Listing> {
    let libraries = keys.or_refused()?.list().map_err(|why| {
        of_kind(
            Kind::Failed,
            format!("This computer can't say which libraries it remembers: {why}."),
        )
    })?;
    Ok(Listing { libraries })
}

/// One line of the list. The label is what any program could have written there.
fn line_of(item: &Item) -> String {
    let id = item
        .library_id
        .map_or_else(|| "no readable id".to_owned(), |id| id.to_string());
    let label = item.label.escape_debug();
    format!("{id}  {label}")
}

/// What `capsule library recent` changes before it shows the list.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Change {
    Remove(Uuid),
    Clear,
    Keep(bool),
    OpenLast(bool),
}

/// What `capsule library recent --json` prints.
#[derive(Debug, Serialize)]
struct Opened {
    /// Whether the app adds what it opens.
    keeps: bool,
    /// Whether the app opens the first one when it starts.
    opens_last: bool,
    libraries: Vec<OpenedOne>,
}

#[derive(Debug, Serialize)]
struct OpenedOne {
    library_id: Uuid,
    name: String,
    path: PathBuf,
    /// What is in the folder now.
    place: Place,
}

/// Run `capsule library recent`.
pub(crate) fn recent(change: Option<Change>, json: bool) -> Result<()> {
    let recent = Recent::of_this_user().ok_or_else(|| {
        of_kind(
            Kind::Failed,
            "This system has no place for a list of opened libraries.",
        )
    })?;
    finish(
        json,
        &Done(recent_with(change, &recent)?),
        |Done(opened)| {
            opened
                .libraries
                .iter()
                .for_each(|one| say(line_of_one(one)));
            if !opened.keeps {
                say("The app keeps no list of the libraries it opens.");
            } else if opened.libraries.is_empty() {
                say("The app has opened no library that is on the list.");
            }
            if opened.opens_last {
                say("The app opens the last library when it starts.");
            }
        },
    )
}

fn recent_with(change: Option<Change>, recent: &Recent) -> Result<Opened> {
    let failed = |error: io::Error| {
        of_kind(
            Kind::Failed,
            format!("The list of opened libraries can't be read or changed: {error}."),
        )
    };
    match change {
        None => {}
        Some(Change::Clear) => recent.clear().map_err(failed)?,
        Some(Change::Keep(keeps)) => recent.keep(keeps).map_err(failed)?,
        Some(Change::OpenLast(opens)) => recent.open_last(opens).map_err(failed)?,
        Some(Change::Remove(id)) => {
            let was_there = recent.remove(id).map_err(failed)?;
            if !was_there {
                return Err(usage(format!("No library on the list has the id {id}.")));
            }
        }
    }
    let list = recent.read().map_err(failed)?;
    let libraries = list.libraries.into_iter().map(|entry| OpenedOne {
        library_id: entry.library_id,
        name: entry.name(),
        place: entry.look(),
        path: entry.path,
    });
    Ok(Opened {
        keeps: list.keeps,
        opens_last: list.opens_last,
        libraries: libraries.collect(),
    })
}

fn line_of_one(one: &OpenedOne) -> String {
    let now = match one.place {
        Place::Here => "",
        Place::Another => "  (another library is there now)",
        Place::NotHere => "  (can't be read now)",
    };
    let path = one.path.to_string_lossy();
    format!("{}  {}{now}", one.library_id, path.escape_debug())
}

#[cfg(test)]
mod tests;
