//! What the app says, from the catalogs under `locales/`, in the user's language.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use capsule_app::edit_folder::{Refused, Report, Taken, Tally, Which, Why};
use capsule_app::pass::{Give, StepFlag, Verb};
use capsule_app::recent::Place;
use capsule_app::remember::{KeyStoreError, NotOpened, NotRemembered};
use capsule_app::session::{ImportFailure, ImportRefused};
use capsule_cli::foreign_export;
use capsule_cli::import_report::dry_run::DryRunReport;
use capsule_cli::import_report::kinds_not_checked;
use capsule_core::culling::GroupCullState;
use capsule_core::sidecar::{CaptureSource, CullFlag};
use capsule_i18n::{Bundle, Value, negotiate, supported_locales};
use capsule_library::export::RefusalReason;
use capsule_library::export::edit::{EditError, Kind as Returned, UnmatchedReason};
use capsule_library::import::{ImportExecutionSummary, ImportStop, NotEnoughSpace, SourceGone};
use capsule_library::progress::Phase;

use crate::browse::{Filter, Kind, Photo};
use crate::import::{Doubt, Far, Whole};
use crate::library::Refusal;
use crate::link::{self, Account, Left, Status};
use crate::pictures::{NoDecoder, Unreadable};
use crate::play;

/// The app's strings in one language.
#[derive(Debug, Clone)]
pub struct Strings(Bundle);

impl Strings {
    /// The strings in the first of `languages` that the catalogs have, else in English.
    ///
    /// `languages` is the user's list as the system gives it, best first: `fr_CA.UTF-8`, `fr`, `C`.
    pub fn for_languages<S: AsRef<str>>(languages: impl IntoIterator<Item = S>) -> Self {
        let tags: Vec<String> = languages
            .into_iter()
            .map(|name| language_tag(name.as_ref()))
            .collect();
        let locale = negotiate(&tags.join(","), supported_locales(), "en");
        tracing::debug!(?tags, locale, "language chosen");
        Self(Bundle::for_locale(&locale))
    }

    /// Whether the language is written from right to left.
    #[must_use]
    pub fn is_right_to_left(&self) -> bool {
        self.0.locale() == "ar"
    }

    /// The string at `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> String {
        self.with(key, &[])
    }

    /// The string at `key`, with `args` in their places.
    #[must_use]
    pub fn with(&self, key: &str, args: &[(&str, Value<'_>)]) -> String {
        debug_assert!(self.0.message(key).is_some(), "no string is called {key}");
        self.0.format(key, args)
    }

    /// Why a library is not open, and what to do about it.
    #[must_use]
    pub fn refusal(&self, refusal: &Refusal) -> String {
        let plain = |key| self.get(key);
        match refusal {
            Refusal::WrongPassphrase => plain("app.open_library.refused.wrong_passphrase"),
            Refusal::InUseHere => plain("app.open_library.refused.in_use_here"),
            Refusal::InUse { pid, host } => self.with(
                "app.open_library.refused.in_use",
                &[
                    ("pid", Value::Int(i64::from(*pid))),
                    ("host", Value::Str(host)),
                ],
            ),
            Refusal::NetworkFilesystem { kind } => self.with(
                "app.open_library.refused.network",
                &[("kind", Value::Str(kind))],
            ),
            Refusal::NotEmpty => plain("app.open_library.refused.not_empty"),
            Refusal::NoLibrary => plain("app.open_library.refused.no_library"),
            Refusal::Away { name } => self.with(
                "app.open_library.refused.away",
                &[("name", Value::Str(name))],
            ),
            Refusal::Another { name } => self.with(
                "app.open_library.refused.another",
                &[("name", Value::Str(name))],
            ),
            Refusal::Newer => plain("app.open_library.refused.newer"),
            Refusal::KeysMissing { file } => self.with(
                "app.open_library.refused.keys_missing",
                &[("file", Value::Str(file))],
            ),
            Refusal::Other(detail) => self.with(
                "app.open_library.refused.other",
                &[("detail", Value::Str(detail))],
            ),
        }
    }
}

impl Strings {
    /// Why the passphrase of a library that this computer remembers is asked for. `None` for one that it
    /// does not.
    #[must_use]
    pub fn not_opened(&self, why: &NotOpened) -> Option<String> {
        match why {
            NotOpened::NotRemembered => None,
            NotOpened::DoesNotFit => Some(self.get("app.remember.outdated")),
            NotOpened::KeyStore(why) => Some(self.and_why(&self.get("app.remember.not_now"), why)),
        }
    }

    /// That the library called `name` is remembered, or why it is not.
    #[must_use]
    pub fn remembered(&self, name: &str, done: &Result<(), NotRemembered>) -> String {
        let say = |key| self.with(key, &[("name", Value::Str(name))]);
        match done {
            Ok(()) => say("app.remember.done"),
            Err(NotRemembered::Nothing(why)) => self.and_why(&say("app.remember.failed"), why),
            Err(NotRemembered::Unsure(why)) => self.and_why(&say("app.remember.unsure"), why),
        }
    }

    /// That the library called `name` is forgotten, or why it may not be.
    #[must_use]
    pub fn forgotten(&self, name: &str, done: &Result<(), KeyStoreError>) -> String {
        let say = |key| self.with(key, &[("name", Value::Str(name))]);
        match done {
            Ok(()) => say("app.remember.forgotten"),
            Err(why) => self.and_why(&say("app.remember.not_forgotten"), why),
        }
    }

    /// `said`, and as a sentence of its own what the key store did.
    fn and_why(&self, said: &str, why: &KeyStoreError) -> String {
        let why = match why {
            KeyStoreError::Absent => self.get("app.remember.store.absent"),
            KeyStoreError::Locked => self.get("app.remember.store.locked"),
            KeyStoreError::NoCollection => self.get("app.remember.store.no_collection"),
            KeyStoreError::TimedOut => self.get("app.remember.store.timed_out"),
            KeyStoreError::Refused(detail) => self.with(
                "app.remember.store.refused",
                &[("detail", Value::Str(detail))],
            ),
        };
        format!("{said} {why}")
    }
}

impl Strings {
    /// Where a library was opened before, and what is there now where that is not the library.
    #[must_use]
    pub fn opened_before(&self, path: &Path, place: Place) -> String {
        let path = path.display();
        let now = match place {
            Place::Here => return path.to_string(),
            Place::Another => self.get("app.recent.another"),
            Place::NotHere => self.get("app.recent.not_here"),
        };
        format!("{path}\n{now}")
    }
}

impl Strings {
    /// Where a library stands with a server, a sentence for each thing there is to say.
    #[must_use]
    pub fn link_status(&self, status: &Status) -> Vec<String> {
        let named = |key, account: &Account| self.with(key, &account_args(account));
        match status {
            Status::Unlinked(_) => vec![self.get("app.link_library.status.unlinked")],
            Status::Unfinished { account, left } => {
                let mut said = vec![named("app.link_library.status.unfinished", account)];
                said.extend(left.map(|left| self.left(left)));
                said
            }
            Status::Linked(Some(account)) => {
                vec![named("app.link_library.status.linked", account)]
            }
            Status::Linked(None) => vec![self.get("app.link_library.status.linked_unnamed")],
        }
    }

    /// How long there is to finish a link.
    #[must_use]
    pub fn left(&self, left: Left) -> String {
        let count = |key, count| self.with(key, &[("count", Value::Int(count))]);
        match left {
            Left::Days(days) => count("app.link_library.left.days", days),
            Left::Hours(hours) => count("app.link_library.left.hours", hours),
            Left::Nothing => self.get("app.link_library.left.nothing"),
        }
    }

    /// Whose password is asked for.
    #[must_use]
    pub fn whose_password(&self, account: &Account) -> String {
        self.with(
            "app.link_library.resume.description",
            &account_args(account),
        )
    }

    /// Why a library is not linked, and what to do about it.
    #[must_use]
    pub fn link_refusal(&self, refusal: &link::Refusal) -> String {
        let plain = |key| self.get(key);
        let other = |detail: &str| {
            let detail = [("detail", Value::Str(detail))];
            self.with("app.link_library.refused.other", &detail)
        };
        match refusal {
            link::Refusal::BadServer => plain("app.link_library.refused.bad_server"),
            link::Refusal::Unreachable => plain("app.link_library.refused.unreachable"),
            link::Refusal::AddressTaken => plain("app.link_library.refused.address_taken"),
            link::Refusal::WrongPassword => plain("app.link_library.refused.wrong_password"),
            link::Refusal::Expired => plain("app.link_library.refused.expired"),
            link::Refusal::SecondFactor => plain("app.link_library.refused.second_factor"),
            link::Refusal::AccountInUse => plain("app.link_library.refused.account_in_use"),
            link::Refusal::OtherAccount => plain("app.link_library.refused.other_account"),
            // A newer server can have a reason that this app has no words for.
            link::Refusal::Server(code) if self.0.message(code).is_some() => plain(code),
            link::Refusal::Server(detail) | link::Refusal::Other(detail) => other(detail),
            link::Refusal::Interrupted => other(&refusal.to_string()),
        }
    }
}

impl Strings {
    /// How many photos and videos there are.
    #[must_use]
    pub fn photo_count(&self, count: usize) -> String {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        self.with(
            "app.open_library.photo_count",
            &[("count", Value::Int(count))],
        )
    }

    /// Which of `count` photos the one at `at` is, the first being 0.
    #[must_use]
    pub fn position(&self, at: usize, count: usize) -> String {
        let (position, total) = ((at + 1).to_string(), count.to_string());
        self.with(
            "app.culling.position",
            &[
                ("position", Value::Str(&position)),
                ("total", Value::Str(&total)),
            ],
        )
    }

    /// What a screen reader says of a photo: what it is, the `day` it was taken as the user's region
    /// writes it, and where it is among `count`.
    #[must_use]
    pub fn cell(&self, photo: &Photo, day: Option<&str>, at: usize, count: usize) -> String {
        let kind = self.get(if photo.is_video {
            "app.media.video"
        } else {
            "app.media.photo"
        });
        let undated = self.get("app.viewer.grid.undated");
        let (position, total) = ((at + 1).to_string(), count.to_string());
        self.with(
            "app.viewer.grid.cell",
            &[
                ("kind", Value::Str(&kind)),
                ("date", Value::Str(day.unwrap_or(&undated))),
                ("position", Value::Str(&position)),
                ("total", Value::Str(&total)),
            ],
        )
    }

    /// Why there is no picture of a photo.
    #[must_use]
    pub fn unreadable(&self, reason: &Unreadable) -> String {
        match reason {
            Unreadable::Video => self.get("app.viewer.unreadable.video"),
            Unreadable::Format(format) => self.with(
                "app.viewer.unreadable.format",
                &[("format", Value::Str(format))],
            ),
            Unreadable::NoDecoder(why) => self.no_decoder(why),
            Unreadable::NotHere => self.get("app.viewer.unreadable.not_here"),
            Unreadable::Other(detail) => self.with(
                "app.viewer.unreadable.other",
                &[("detail", Value::Str(detail))],
            ),
        }
    }

    /// Why no HEIC has a picture on this computer.
    #[must_use]
    pub fn no_decoder(&self, why: &NoDecoder) -> String {
        match why {
            NoDecoder::WithoutHevc(library) => {
                let library = library.display().to_string();
                self.with(
                    "app.pictures.no_decoder.without_hevc",
                    &[("library", Value::Str(&library))],
                )
            }
            NoDecoder::Unfit(version) => {
                let version = version.to_string();
                self.with(
                    "app.pictures.no_decoder.unfit",
                    &[("version", Value::Str(&version))],
                )
            }
            NoDecoder::NoFfmpeg => self.get("app.pictures.no_decoder.no_ffmpeg"),
            NoDecoder::GivenUp => self.get("app.pictures.no_decoder.given_up"),
        }
    }

    /// The making of what was missing came to an end before its time.
    #[must_use]
    pub fn pictures_failed(&self, detail: &str) -> String {
        self.with("app.pictures.failed", &[("detail", Value::Str(detail))])
    }

    /// Of how many photos no preview could be made.
    #[must_use]
    pub fn pictures_left_out(&self, count: usize) -> String {
        self.counted("app.pictures.left_out", count)
    }

    /// Why a video was not opened in the system's player, and what to do about it.
    #[must_use]
    pub fn unopened(&self, refusal: &play::Refusal) -> String {
        match refusal {
            play::Refusal::NotHere => self.get("app.viewer.unreadable.not_here"),
            play::Refusal::FromGuest => self.get("app.viewer.player.from_guest"),
            play::Refusal::NoPlayer => self.get("app.viewer.player.none"),
            play::Refusal::Other(detail) => self.with(
                "app.viewer.player.failed",
                &[("detail", Value::Str(detail))],
            ),
        }
    }
}

impl Strings {
    fn counted(&self, key: &str, count: usize) -> String {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        self.with(key, &[("count", Value::Int(count))])
    }

    /// What a verb of the culling pass is called on a button and in the list of the keys.
    #[must_use]
    pub fn verb(&self, verb: Verb) -> String {
        self.get(match verb {
            Verb::Pick => "app.culling.action.pick",
            Verb::Neutral => "app.culling.action.unflag",
            Verb::Reject => "app.culling.action.reject",
            Verb::Stars(stars) => return self.stars(stars),
            Verb::Next => "app.culling.action.next",
            Verb::Previous => "app.culling.action.previous",
            Verb::ExpandStack => "app.culling.stack.show_any",
            Verb::CollapseStack => "app.culling.stack.hide",
            Verb::Undo => "app.culling.action.undo",
            Verb::Sweep => "app.culling.action.sweep",
        })
    }

    /// A flag.
    #[must_use]
    pub fn flag(&self, flag: CullFlag) -> String {
        self.get(match flag {
            CullFlag::Pick => "app.culling.flag.pick",
            CullFlag::Neutral => "app.culling.flag.unflagged",
            CullFlag::Reject => "app.culling.flag.reject",
        })
    }

    /// A number of stars.
    #[must_use]
    pub fn stars(&self, stars: u8) -> String {
        match stars {
            0 => self.get("app.culling.stars.none"),
            stars => self.counted("app.culling.stars.count", stars.into()),
        }
    }

    /// The filter for this many stars or more.
    #[must_use]
    pub fn stars_at_least(&self, stars: u8) -> String {
        self.counted("app.culling.stars.at_least", stars.into())
    }

    /// The filter for photos, or for videos.
    #[must_use]
    pub fn kind(&self, kind: Kind) -> String {
        self.get(match kind {
            Kind::Photo => "app.search.filter.media.photo",
            Kind::Video => "app.search.filter.media.video",
        })
    }

    /// What a verdict gives.
    #[must_use]
    pub fn given(&self, give: Give) -> String {
        match give {
            Give::Flag(flag) => self.flag(flag),
            Give::Stars(stars) => self.stars(stars),
        }
    }

    /// What a photo or a stack was given: its flag, and its stars where it has some.
    #[must_use]
    pub fn graded(&self, flag: StepFlag, stars: u8) -> String {
        let flag = match flag {
            StepFlag::Photo(flag) => self.flag(flag),
            StepFlag::Stack { state, members } => {
                let state = self.get(match state {
                    GroupCullState::AllRejected => "app.culling.stack.all_rejected",
                    GroupCullState::AnyPick => "app.culling.stack.any_pick",
                    GroupCullState::Mixed => "app.culling.stack.mixed",
                });
                let members = self.counted("app.culling.stack.members", members);
                let summary = [
                    ("state", Value::Str(&state)),
                    ("members", Value::Str(&members)),
                ];
                self.with("app.culling.stack.summary", &summary)
            }
        };
        if stars == 0 {
            return flag;
        }
        let stars = self.stars(stars);
        let both = [("flag", Value::Str(&flag)), ("stars", Value::Str(&stars))];
        self.with("app.culling.graded", &both)
    }

    /// What a screen reader says of a photo that the user came to: what it was given, and which it is.
    #[must_use]
    pub fn announcement(&self, graded: &str, position: &str) -> String {
        let both = [
            ("flag", Value::Str(graded)),
            ("position", Value::Str(position)),
        ];
        self.with("app.culling.announcement", &both)
    }

    /// What a filter leaves, a few words for each thing it asks for.
    #[must_use]
    pub fn filter(&self, filter: Filter) -> Vec<String> {
        let flag = filter.flag.map(|flag| self.flag(flag));
        let stars = (filter.stars > 0).then(|| self.stars_at_least(filter.stars));
        let kind = filter.kind.map(|kind| self.kind(kind));
        [flag, stars, kind].into_iter().flatten().collect()
    }

    /// How many photos are selected.
    #[must_use]
    pub fn selected(&self, count: usize) -> String {
        self.counted("app.timeline.selection.count", count)
    }

    /// The question before many photos change.
    #[must_use]
    pub fn change_many(&self, count: usize) -> String {
        self.counted("app.culling.many.title", count)
    }

    /// The question before the rejects go to the trash.
    #[must_use]
    pub fn sweep(&self, count: usize) -> String {
        self.counted("app.culling.sweep.title", count)
    }

    /// The button that shows each of the `count` versions of a photo.
    #[must_use]
    pub fn show_versions(&self, count: usize) -> String {
        self.counted("app.culling.stack.show", count)
    }

    /// The button that moves the `count` rejects to the trash.
    #[must_use]
    pub fn sweep_these(&self, count: usize) -> String {
        self.counted("app.culling.review.sweep", count)
    }

    /// What the page of the rejects is for. They are from the list called `list`.
    #[must_use]
    pub fn review(&self, list: &str) -> String {
        let list = [("list", Value::Str(list))];
        self.with("app.culling.review.explanation", &list)
    }

    /// How many went there.
    #[must_use]
    pub fn swept(&self, count: usize) -> String {
        self.counted("app.culling.sweep.done", count)
    }
}

/// Writes a number of bytes as the user's region does.
pub type Size = fn(u64) -> String;

impl Strings {
    /// How many files, and their size.
    #[must_use]
    pub fn tally(&self, files: usize, size: &str) -> String {
        let count = i64::try_from(files).unwrap_or(i64::MAX);
        let args = [("count", Value::Int(count)), ("size", Value::Str(size))];
        self.with("app.import_folders.tally", &args)
    }

    /// A sentence for each of `counts` that is not zero, by its key.
    fn counts(&self, counts: &[(&str, usize)]) -> Vec<String> {
        let counts = counts.iter().filter(|(_, count)| *count > 0);
        counts
            .map(|(key, count)| self.counted(&format!("app.import_folders.count.{key}"), *count))
            .collect()
    }

    /// How many files of which `kinds` could not be checked for damage, if there are any.
    fn not_checked(&self, kinds: &BTreeMap<String, usize>) -> Option<String> {
        let count = i64::try_from(kinds.values().sum::<usize>()).unwrap_or(i64::MAX);
        let named = kinds_not_checked(kinds);
        let args = [
            ("count", Value::Int(count)),
            ("kinds", Value::Str(&named)),
            ("command", Value::Str("capsule inspect --decode")),
        ];
        (count > 0).then(|| self.with("app.import_folders.count.not_checked", &args))
    }

    /// What an import would do, a sentence for each thing there is to say.
    #[must_use]
    pub fn dry_run(&self, report: &DryRunReport, size: Size) -> Vec<String> {
        let files = self.tally(report.would_import, &size(report.planned_bytes));
        let files = [("files", Value::Str(&files))];
        let mut said = vec![self.with("app.import_folders.check.result", &files)];
        said.extend(self.counts(&[
            ("duplicates", report.duplicates),
            ("in_trash", report.duplicates_in_trash),
            ("put_back", report.originals_put_back),
            ("lost_before", report.lost_photos_imported),
            ("failed", report.errors),
            ("empty", report.empty + report.beside_empty),
            ("empty_other", report.other_empty),
            (
                "left_damaged",
                report.damaged - report.damaged_included + report.beside_damaged,
            ),
            ("damaged_taken", report.damaged_included),
            ("cannot_tell", report.cannot_tell),
        ]));
        said.extend(self.not_checked(&report.not_checked_kinds));
        said.extend(self.counts(&[
            ("excluded", report.excluded),
            ("links", report.links_not_followed),
            ("unpaired", report.sidecars_without_pair),
            ("by_file", report.dated_by_filesystem),
            ("undated", report.undated),
            ("no_preview", report.derivatives_deferred),
        ]));
        said
    }

    /// What is said below the path of a file that is not plainly sound: why, and where its whole copy
    /// is.
    #[must_use]
    pub fn doubt(&self, doubt: &Doubt) -> String {
        let whole = doubt.whole.as_ref().map(|whole| match whole {
            Whole::InLibrary => self.get("app.import_folders.damaged.in_library"),
            Whole::At(path) => {
                let path = [("path", Value::Str(path))];
                self.with("app.import_folders.damaged.whole_at", &path)
            }
        });
        [Some(doubt.why.clone()), whole]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// What an import did, a sentence for each thing there is to say. Why it stopped comes first.
    #[must_use]
    pub fn import_done(&self, summary: &ImportExecutionSummary, size: Size) -> Vec<String> {
        let mut said = Vec::new();
        match &summary.stopped {
            // The title says that it was stopped.
            None | Some(ImportStop::Cancelled) => {}
            Some(ImportStop::SourceGone(gone)) => said.extend(self.source_gone(gone)),
            Some(ImportStop::LibraryGone(gone)) => said.push(self.gone(&gone.0)),
            Some(ImportStop::NoSpace(space)) => said.push(self.no_space(*space, size)),
        }
        if summary.nothing_read && summary.stopped.is_none() {
            said.push(self.get("app.import_folders.nothing_read"));
        }
        said.push(self.counted(
            "app.import_folders.count.imported",
            summary.imported_count(),
        ));
        said.extend(self.counts(&[
            ("not_reached", summary.not_reached),
            ("duplicates", summary.duplicate_count()),
            ("in_trash", summary.in_trash_count()),
            ("put_back", summary.put_back_count()),
            ("lost_before", summary.decided.lost_before),
            ("failed", summary.error_count()),
            (
                "empty",
                summary.empty_count() + summary.beside_empty_count(),
            ),
            ("empty_other", summary.other_empty_count()),
            (
                "left_damaged",
                summary.damaged_count() + summary.beside_damaged_count(),
            ),
        ]));
        said.extend(self.not_checked(&summary.not_checked));
        said.extend(self.counts(&[
            ("not_joined", summary.not_joined.len()),
            ("excluded", summary.excluded_count()),
            ("links", summary.link_not_followed_count()),
            ("unpaired", summary.sidecar_without_pair_count()),
            ("by_file", summary.dated_by(CaptureSource::Filesystem)),
            ("import_time", summary.dated_by(CaptureSource::ImportClock)),
            ("no_preview", summary.deferred_derivative_count()),
            ("damaged", summary.decode_failed_count()),
        ]));
        said
    }

    /// Why nothing was imported, and what to do about it.
    #[must_use]
    pub fn import_failure(&self, failure: &ImportFailure, library: &Path, size: Size) -> String {
        match failure {
            ImportFailure::SourceGone(gone) => self.source_gone(gone).join("\n"),
            ImportFailure::LibraryGone(gone) => self.gone(&gone.0),
            ImportFailure::NoSpace(space) => self.no_space(*space, size),
            ImportFailure::Export(found) => {
                let listed = |(mut paths, more): (Vec<String>, usize)| {
                    if more > 0 {
                        paths.push(format!("+ {more}"));
                    }
                    paths.join("\n")
                };
                let mut said = Vec::new();
                if !found.loose.is_empty() {
                    let files = listed(found.loose_lines());
                    let files = [("files", Value::Str(&files))];
                    said.push(self.with("app.import_folders.failed.export_loose", &files));
                }
                if let Some(command) = foreign_export::command(found, library) {
                    let folders = listed(found.export_lines());
                    let both = [
                        ("folders", Value::Str(&folders)),
                        ("command", Value::Str(&command)),
                    ];
                    said.push(self.with("app.import_folders.failed.export", &both));
                }
                said.join("\n\n")
            }
            ImportFailure::Folder(error) => {
                let detail = error.to_string();
                let detail = [("detail", Value::Str(&detail))];
                self.with("app.import_folders.failed.folder", &detail)
            }
            ImportFailure::Other(detail) => {
                let detail = [("detail", Value::Str(detail))];
                self.with("app.import_folders.failed.other", &detail)
            }
        }
    }

    /// That a source is no longer there, and at which file it went away, where that is known. If it is
    /// the file that takes the disk away, no import comes further until it is left out.
    fn source_gone(&self, gone: &SourceGone) -> Vec<String> {
        let mut said = vec![self.gone(&gone.0)];
        if let Some(file) = &gone.1 {
            let file = file.display().to_string();
            let file = [("file", Value::Str(&file))];
            said.push(self.with("app.import_folders.stopped.source_gone_at", &file));
        }
        said
    }

    /// That `path`, a source or the library, is no longer there.
    fn gone(&self, path: &Path) -> String {
        let path = path.display().to_string();
        let path = [("path", Value::Str(&path))];
        self.with("app.import_folders.stopped.source_gone", &path)
    }

    fn no_space(&self, space: NotEnoughSpace, size: Size) -> String {
        let (needed, available) = (size(space.needed), size(space.available));
        let both = [
            ("needed", Value::Str(&needed)),
            ("available", Value::Str(&available)),
        ];
        self.with("app.import_folders.stopped.no_space", &both)
    }

    /// How many of the files are done.
    #[must_use]
    pub fn files_done(&self, done: u64, total: u64) -> String {
        let (done, total) = (done.to_string(), total.to_string());
        let both = [("done", Value::Str(&done)), ("total", Value::Str(&total))];
        self.with("app.import_folders.progress", &both)
    }

    /// How far a check or an import is, the most important first. `size` words an amount of data.
    #[must_use]
    pub fn far(&self, far: &Far, size: impl Fn(u64) -> String) -> String {
        let done = far.now.done;
        let mut said = vec![self.get(doing(far.now.phase))];
        match far.now.total {
            None if done.files > 0 => {
                let count = i64::try_from(done.files).unwrap_or(i64::MAX);
                said.push(self.with("app.progress.files", &[("count", Value::Int(count))]));
            }
            None => {}
            Some(total) => {
                said.push(self.files_done(done.files, total.files));
                if total.bytes > 0 {
                    let (done, total) = (size(done.bytes.min(total.bytes)), size(total.bytes));
                    let both = [("done", Value::Str(&done)), ("total", Value::Str(&total))];
                    said.push(self.with("app.progress.bytes", &both));
                }
            }
        }
        if let Some(rate) = far.rate {
            let rate = size(rate);
            said.push(self.with("app.import_folders.rate", &[("size", Value::Str(&rate))]));
        }
        said.extend(far.left.map(|left| self.time_left(left)));
        said.join(" · ")
    }

    /// About how long there is to wait. It is a guess, so it is told roughly and never as too short.
    #[must_use]
    pub fn time_left(&self, left: Duration) -> String {
        let minutes = left.as_secs().div_ceil(60);
        let count = |key: &str, count: u64| {
            let count = i64::try_from(count).unwrap_or(i64::MAX);
            let key = format!("app.import_folders.left.{key}");
            self.with(&key, &[("count", Value::Int(count))])
        };
        match minutes {
            0..=90 => count("minutes", minutes.max(1)),
            91..=2880 => count("hours", minutes.div_ceil(60)),
            _ => count("days", minutes.div_ceil(1440)),
        }
    }
}

impl Strings {
    /// What a run of an edit folder is doing.
    #[must_use]
    pub fn edit_running(&self, which: Which) -> String {
        self.get(match which {
            Which::Send => "app.edit_folder.running.send",
            Which::Check => "app.edit_folder.running.check",
            Which::Collect => "app.edit_folder.running.collect",
        })
    }

    /// What a run of an edit folder did, or would do, a sentence for each thing there is to say.
    #[must_use]
    pub fn edit_done(&self, report: &Report) -> Vec<String> {
        let stopped = (!report.is_finished).then(|| self.get("app.edit_folder.stopped"));
        let counts = report.counts.iter().map(|(tally, count)| {
            let key = match tally {
                Tally::Sent => "app.edit_folder.count.sent",
                Tally::AlreadyThere => "app.edit_folder.count.already_there",
                Tally::Pictures => "app.edit_folder.count.pictures",
                Tally::Changed => "app.edit_folder.count.changed",
                Tally::Attached => "app.edit_folder.count.attached",
                Tally::Unchanged => "app.edit_folder.count.unchanged",
                Tally::AlreadyHeld => "app.edit_folder.count.already_held",
                Tally::Deleted => "app.edit_folder.count.deleted",
                Tally::Left if report.which == Which::Send => "app.edit_folder.count.not_sent",
                Tally::Left => "app.edit_folder.count.not_collected",
            };
            self.counted(key, *count)
        });
        let mut said: Vec<String> = stopped.into_iter().chain(counts).collect();
        if said.is_empty() {
            said.push(self.get("app.edit_folder.nothing"));
        }
        said
    }

    /// What a file that came back is.
    #[must_use]
    pub fn edit_taken(&self, file: &Taken) -> String {
        let key = match file.kind {
            Returned::Picture => "app.edit_folder.taken.picture",
            Returned::ChangedPhoto => "app.edit_folder.taken.changed",
            Returned::Attached => "app.edit_folder.taken.attached",
        };
        self.with(key, &[("name", Value::Str(&file.photo))])
    }

    /// Why a file was not sent or not collected, and what to do about it.
    #[must_use]
    pub fn edit_left(&self, why: &Why) -> String {
        self.get(match why {
            Why::Unfinished => "app.edit_folder.why.unfinished",
            Why::Unmatched(UnmatchedReason::NoPhoto) => "app.edit_folder.why.no_photo",
            Why::Unmatched(UnmatchedReason::SeveralPhotos) => "app.edit_folder.why.several_photos",
            Why::Unmatched(UnmatchedReason::PhotoGone) => "app.edit_folder.why.photo_gone",
            Why::Unmatched(UnmatchedReason::InTrash) => "app.edit_folder.why.in_trash",
            Why::Unmatched(UnmatchedReason::Name) => "app.edit_folder.why.name",
            Why::Unmatched(UnmatchedReason::NotAFile) => "app.edit_folder.why.not_a_file",
            Why::Differs => "app.edit_folder.why.differs",
            Why::Refused(RefusalReason::Hidden) => "app.edit_folder.why.hidden",
            Why::Refused(RefusalReason::Trashed) => "app.edit_folder.why.trashed",
            Why::Refused(reason) => return self.edit_failed(&reason.to_string()),
            Why::Failed(detail) => return self.edit_failed(detail),
        })
    }

    /// Why a run of an edit folder did not start.
    #[must_use]
    pub fn edit_refused(&self, refused: Refused) -> String {
        match refused {
            Refused::NoFolder => self.get("app.edit_folder.refused.no_folder"),
            Refused::NoPhoto => self.get("app.edit_folder.refused.no_photo"),
            Refused::Session(ImportRefused::Running) => self.get("app.edit_folder.refused.busy"),
            Refused::Session(ended @ ImportRefused::Ended(_)) => {
                self.edit_failed(&ended.to_string())
            }
        }
    }

    /// Why an edit folder cannot be used, and what to do about it.
    #[must_use]
    pub fn edit_error(&self, error: &EditError) -> String {
        match error {
            EditError::Occupied(path) => {
                let path = path.display().to_string();
                let path = [("path", Value::Str(&path))];
                self.with("app.edit_folder.refused.occupied", &path)
            }
            EditError::NoRecord(_) => self.get("app.edit_folder.refused.no_record"),
            EditError::InLibrary(_) => self.get("app.edit_folder.refused.in_library"),
            other => self.edit_failed(&other.to_string()),
        }
    }

    fn edit_failed(&self, detail: &str) -> String {
        let detail = [("detail", Value::Str(detail))];
        self.with("app.edit_folder.failed", &detail)
    }

    /// The button that sends what is selected.
    #[must_use]
    pub fn send_selected(&self, count: usize) -> String {
        self.counted("app.edit_folder.send.selected", count)
    }

    /// The button that sends all that is shown.
    #[must_use]
    pub fn send_shown(&self, count: usize) -> String {
        self.counted("app.edit_folder.send.shown", count)
    }
}

fn account_args(account: &Account) -> [(&str, Value<'_>); 2] {
    [
        ("email", Value::Str(&account.email)),
        ("server", Value::Str(&account.server)),
    ]
}

/// The BCP 47 tag of a POSIX locale name. The script says which Chinese it is, and the name only
/// implies it.
fn language_tag(name: &str) -> String {
    let name = name.split(['.', '@']).next().unwrap_or(name);
    match name {
        "zh_TW" | "zh_HK" | "zh_MO" => "zh-Hant".to_owned(),
        _ => name.replace('_', "-"),
    }
}

/// The string that says what a task does in `phase`.
const fn doing(phase: Phase) -> &'static str {
    match phase {
        Phase::Listing => "app.import_folders.planning",
        Phase::Pairing => "app.progress.pairing",
        Phase::Checking => "app.import_folders.check.running",
        Phase::Dating => "app.progress.dating",
        Phase::Preparing => "app.progress.preparing",
        Phase::Importing => "app.progress.importing",
        Phase::Previewing => "app.pictures.making",
        // `Originals` is while whole copies of damaged files are looked for. The others are not in a
        // check or an import.
        Phase::Originals | Phase::Records | Phase::Indexing | Phase::Exporting => {
            "app.progress.working"
        }
    }
}

#[cfg(test)]
mod tests;
