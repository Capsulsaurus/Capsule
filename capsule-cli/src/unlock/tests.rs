use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use capsule_app::remember::KeyStoreError;
use capsule_app::remember::testing::MockKeyStore;
use capsule_core::crypto::primitives::Argon2Params;
use tempfile::TempDir;

use super::*;
use crate::failure::Failure;

const PASSPHRASE: &str = "a long passphrase";

const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A person who answers from a script, and what they were told and asked.
#[derive(Default)]
struct Scripted {
    is_there: bool,
    passphrases: VecDeque<&'static str>,
    agrees: bool,
    heard: Vec<String>,
    asked: usize,
}

impl Person for Scripted {
    fn is_there(&self) -> bool {
        self.is_there
    }
    fn say(&mut self, line: &str) {
        self.heard.push(line.to_owned());
    }
    fn agrees(&mut self, _: &str) -> Result<bool> {
        self.asked += 1;
        Ok(self.agrees)
    }
    fn passphrase(&mut self, _: &Path, _: bool) -> Result<Zeroizing<String>> {
        let next = self.passphrases.pop_front();
        next.map(|typed| Zeroizing::new(typed.to_owned()))
            .ok_or_else(|| usage("the passphrase was asked for"))
    }
}

/// Somebody at a terminal who types these.
fn typing(passphrases: &[&'static str]) -> Scripted {
    Scripted {
        is_there: true,
        passphrases: passphrases.iter().copied().collect(),
        ..Scripted::default()
    }
}

struct Setting {
    _dir: TempDir,
    root: PathBuf,
    store: Arc<MockKeyStore>,
    keys: Keys,
}

fn setting() -> Setting {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("library");
    std::fs::create_dir(&root).unwrap();
    drop(Workspace::create_with_params(&root, PASSPHRASE.as_bytes(), FAST).unwrap());
    let store = Arc::new(MockKeyStore::new());
    let keys = Keys {
        store: Some(Box::new(store.clone())),
        asks: false,
        notes: Notes::new(dir.path().join("notes")),
    };
    Setting {
        _dir: dir,
        root,
        store,
        keys,
    }
}

impl Setting {
    fn id(&self) -> Uuid {
        Workspace::library_id(&self.root).unwrap().unwrap()
    }

    fn remember(&self) {
        remember_with(&self.root, true, &self.keys, &mut typing(&[PASSPHRASE])).unwrap();
    }

    fn unlock(&self, stdin: bool, person: &mut Scripted) -> Result<Unlock> {
        unlock_from(&self.root, stdin, &self.keys, person)
    }

    fn open(&self, unlock: &Unlock) -> Workspace {
        open_as_it_is(&self.root, unlock.credential()).unwrap()
    }
}

fn kind_of(report: &eyre::Report) -> Kind {
    Failure::of(report).kind
}

#[test]
fn a_remembered_library_opens_with_nobody_there() {
    let setting = setting();
    setting.remember();
    let mut nobody = Scripted::default();
    let unlock = setting.unlock(false, &mut nobody).unwrap();
    assert!(matches!(unlock, Unlock::Key(_)));
    assert_eq!(setting.open(&unlock).device_id(), setting.id());
    assert!(nobody.heard.is_empty());
}

/// A passphrase that is sent goes first, so a script behaves alike on every computer.
#[test]
fn a_passphrase_from_stdin_leaves_the_key_store_alone() {
    let setting = setting();
    setting.remember();
    let calls = setting.store.state().calls;
    let mut script = typing(&["wrong"]);
    let unlock = setting.unlock(true, &mut script).unwrap();
    assert!(matches!(unlock, Unlock::Passphrase { .. }));
    assert!(open_as_it_is(&setting.root, unlock.credential()).is_err());
    assert_eq!(setting.store.state().calls, calls);
}

/// A library without an account has no id. Its passphrase is chosen as ever.
#[test]
fn a_library_without_an_account_is_not_looked_for() {
    let mut setting = setting();
    let unused = setting.root.with_file_name("unused");
    drop(capsule_library::library::init_library(&unused, "Photos").unwrap());
    setting.root = unused;
    let mut person = typing(&["new"]);
    setting.unlock(false, &mut person).unwrap();
    assert_eq!(setting.store.state().calls, 0);
    assert!(person.heard.is_empty());

    let refused = remember_with(&setting.root, true, &setting.keys, &mut typing(&["new"]));
    assert_eq!(kind_of(&refused.unwrap_err()), Kind::Usage);
    assert!(!Workspace::has_account(&setting.root).unwrap());
}

#[test]
fn the_prompt_says_why_it_comes_and_mentions_remembering() {
    let setting = setting();
    let mut person = typing(&[PASSPHRASE]);
    setting.unlock(false, &mut person).unwrap();
    assert!(person.heard[0].contains("capsule library remember --library"));

    for why in [
        KeyStoreError::Absent,
        KeyStoreError::Locked,
        KeyStoreError::NoCollection,
        KeyStoreError::TimedOut,
        KeyStoreError::Refused("a reason".to_owned()),
    ] {
        // Who never let the computer remember this library reads nothing of its key store.
        setting.store.state().down = Some(why.clone());
        let mut person = typing(&[PASSPHRASE]);
        setting.unlock(false, &mut person).unwrap();
        assert!(person.heard.is_empty(), "{:?}", person.heard);

        setting.store.state().down = None;
        setting.remember();
        setting.store.state().down = Some(why.clone());
        let mut person = typing(&[PASSPHRASE]);
        let unlock = setting.unlock(false, &mut person).unwrap();
        assert!(matches!(unlock, Unlock::Passphrase { .. }));
        assert_eq!(person.heard.len(), 1);
        assert!(
            person.heard[0].contains(&why.to_string()),
            "{:?}",
            person.heard
        );
        setting.store.state().down = None;
        forget_with(&Which::Id(setting.id()), &setting.keys).unwrap();
    }
}

/// A form opens a library with what is typed there, else with what this computer remembers, and says
/// why it can't.
#[test]
fn a_form_takes_the_passphrase_first_and_then_what_is_remembered() {
    let setting = setting();
    let typed = |text: &str| unlock_typed(&setting.root, text, &setting.keys);
    let why = || typed("").map(drop).unwrap_err();
    assert_eq!(kind_of(&why()), Kind::Usage);
    assert!(
        why()
            .to_string()
            .starts_with("Enter the library passphrase. `capsule library remember")
    );

    setting.remember();
    let calls = setting.store.state().calls;
    let unlock = typed("wrong").unwrap();
    assert!(matches!(unlock, Unlock::Passphrase { .. }));
    assert!(Gate::of(&unlock).open_typed().is_ok());
    assert_eq!(setting.store.state().calls, calls);

    let unlock = typed("").unwrap();
    assert!(matches!(unlock, Unlock::Key(_)));
    assert_eq!(setting.open(&unlock).device_id(), setting.id());
    let refused = Gate::of(&unlock).open_typed().map(drop).unwrap_err();
    assert!(refused.to_string().contains("Type it in the form"));

    setting.store.state().down = Some(KeyStoreError::Locked);
    assert!(why().to_string().contains("the key store is locked"));
    setting.store.state().down = None;
    forget_with(&Which::Id(setting.id()), &setting.keys).unwrap();
    setting.store.state().down = Some(KeyStoreError::Locked);
    assert_eq!(why().to_string(), "Enter the library passphrase.");
    setting.store.state().down = None;

    setting.store.add(setting.id(), &[7; 32]);
    assert!(why().to_string().contains("any more"));
    assert!(why().to_string().ends_with("replaces it."));
}

#[test]
fn a_key_that_does_not_fit_is_replaced_only_when_the_person_wants_it() {
    let setting = setting();
    setting.store.add(setting.id(), &[7; 32]);
    let secrets = || -> Vec<Vec<u8>> {
        let state = setting.store.state();
        state.items.values().map(|item| item.2.clone()).collect()
    };
    let mut person = typing(&[PASSPHRASE]);
    let unlock = setting.unlock(false, &mut person).unwrap();
    assert!(person.heard[0].contains("any more"));
    let ws = setting.open(&unlock);
    let replace = |is_json, person: &mut Scripted| {
        replace_if_wanted(&ws, &unlock, is_json, &setting.keys, person).unwrap();
        person.asked
    };

    assert_eq!(replace(true, &mut person), 0, "a caller that reads JSON");
    assert_eq!(replace(false, &mut Scripted::default()), 0, "nobody there");
    assert_eq!(replace(false, &mut person), 1);
    assert_eq!(secrets(), [vec![7; 32]], "the person said no");
    person.agrees = true;
    assert_eq!(replace(false, &mut person), 2);
    let key = Workspace::unlock_key(&setting.root, PASSPHRASE.as_bytes()).unwrap();
    assert_eq!(secrets(), [key.as_bytes().to_vec()]);
}

/// SR4: what the computer remembers opens the library, and not the hidden photos or the trash.
#[test]
fn the_gate_asks_for_the_passphrase_once_and_takes_no_other() {
    let setting = setting();
    // Typed or sent in this run: it is not asked for again.
    let typed = setting.unlock(true, &mut typing(&[PASSPHRASE])).unwrap();
    let ws = setting.open(&typed);
    let mut nobody = Scripted::default();
    assert!(Gate::of(&typed).open_for(&ws, &mut nobody).is_ok());
    drop(ws);

    setting.remember();
    let remembered = setting.unlock(false, &mut nobody).unwrap();
    let ws = setting.open(&remembered);
    let gate = Gate::of(&remembered);
    let refused = gate.open_for(&ws, &mut nobody).map(drop).unwrap_err();
    assert_eq!(kind_of(&refused), Kind::Usage);
    assert!(refused.to_string().contains("--passphrase-stdin"));
    let mut person = typing(&["wrong", PASSPHRASE]);
    assert!(gate.open_for(&ws, &mut person).is_err());
    assert!(gate.open_for(&ws, &mut person).is_ok());
    assert!(person.passphrases.is_empty());
}

#[test]
fn remembering_says_what_it_costs_and_takes_only_the_right_passphrase() {
    let setting = setting();
    let mut person = typing(&["wrong", PASSPHRASE]);
    let remember =
        |person: &mut Scripted| remember_with(&setting.root, false, &setting.keys, person);
    let refused = remember(&mut person).unwrap_err();
    assert_eq!(kind_of(&refused), Kind::Usage);
    assert!(setting.store.state().items.is_empty());
    assert_eq!(person.heard, [COST]);
    let kept = remember(&mut person).unwrap();
    assert_eq!(kept.library_id, setting.id());

    let listed = list_with(&setting.keys).unwrap().libraries;
    assert_eq!(listed.len(), 1);
    assert!(line_of(&listed[0]).starts_with(&setting.id().to_string()));

    // The key is stored beside an old one that stays: the person learns that it may be there.
    let stuck = setting.store.add(setting.id(), &[7; 32]);
    setting.store.state().stuck = vec![stuck];
    setting.store.state().adds_beside = true;
    let refused = remember(&mut typing(&[PASSPHRASE])).unwrap_err();
    assert!(refused.to_string().contains("may remember"), "{refused}");

    // The passphrase is not asked for when it would be for nothing.
    setting.store.state().down = Some(KeyStoreError::Absent);
    let refused = remember(&mut Scripted::default()).unwrap_err();
    assert!(
        refused.to_string().contains("no key store answers"),
        "{refused}"
    );
    let refused = list_with(&setting.keys).unwrap_err();
    assert!(refused.to_string().contains("no key store answers"));
}

#[test]
fn a_library_that_is_gone_is_forgotten_by_its_id() {
    let setting = setting();
    setting.remember();
    let id = setting.id();
    std::fs::remove_dir_all(&setting.root).unwrap();
    assert!(forget_with(&Which::At(&setting.root), &setting.keys).is_err());
    let forget = || forget_with(&Which::Id(id), &setting.keys);
    setting.store.state().locked = true;
    assert!(forget().unwrap_err().to_string().contains("locked"));
    setting.store.state().locked = false;
    assert!(forget().unwrap().was_remembered);
    assert!(!forget().unwrap().was_remembered);
    assert!(list_with(&setting.keys).unwrap().libraries.is_empty());
}

#[test]
fn a_system_without_a_key_store_asks_as_ever_and_says_so_when_told_to_remember() {
    let mut setting = setting();
    setting.keys.store = None;
    let mut person = typing(&[PASSPHRASE]);
    setting.unlock(false, &mut person).unwrap();
    assert!(person.heard.is_empty());
    let refused = remember_with(&setting.root, false, &setting.keys, &mut person);
    assert_eq!(kind_of(&refused.unwrap_err()), Kind::Failed);
}

#[test]
fn the_key_store_asks_only_on_the_persons_own_screen() {
    let on = |set: &[&str]| on_own_screen(&|name| set.contains(&name));
    assert!(on(&["WAYLAND_DISPLAY"]));
    assert!(on(&["DISPLAY"]));
    assert!(!on(&[]));
    assert!(!on(&["DISPLAY", "SSH_CONNECTION"]));
    assert!(!on(&["WAYLAND_DISPLAY", "SSH_TTY"]));
}

/// What another program wrote in a label does not reach the terminal as a control sequence.
#[test]
fn a_label_is_printed_without_control_characters() {
    let item = Item {
        library_id: None,
        label: "a\u{1b}[2J\nb".to_owned(),
        place: String::new(),
    };
    assert!(!line_of(&item).contains(char::is_control));
}
