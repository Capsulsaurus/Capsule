//! The process that reads one HEIC with the system's decoders, and the side that asks it.
//!
//! The program starts itself once more with [`ARGUMENT`]. The file goes to its standard input, and
//! its standard output gives a [`Reply`] and then the pixels. Nothing that comes back is trusted: a
//! hostile file may have taken the process over. It is ended after its answer, or when it has not
//! given one in time, and never waited for longer: a process stuck in a graphics driver may not even
//! end when it is killed.
//!
//! The process gives up what it does not need: it writes no core dump, which would hold the photo,
//! has a limit on its memory, and ends with the program that started it. It is not yet kept from the
//! disk and the network (design/clients, D1).

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use capsule_core::lqip::RgbaImage;
use capsule_core::media::{
    DecodedImage, FormatOp, HeicRefusal, MAX_DECODE_PIXELS, MediaError, MediaMetadata, StillFormat,
    heic_decoders, heic_still, probe_heic, read_heic_pixels,
};
use serde::{Deserialize, Serialize};

use super::{HeicReport, LARGE_PIXELS, Place, UnfitFfmpeg, ffmpeg};

/// What makes a start of the program this process and not the program.
const ARGUMENT: &str = "__read-heic";

/// The variable that names a folder with an FFmpeg of the user's own. Only the process that reads a HEIC looks there.
const FFMPEG_FOLDER: &str = "CAPSULE_FFMPEG_DIR";

/// The variable that, set to `off`, keeps the program from opening a decoder of the system.
const SWITCH: &str = "CAPSULE_HEIC";

/// How long one file may take for each [`LARGE_PIXELS`] it has or begins. A 48-megapixel photo takes a
/// second or two on one core.
const LIMIT: Duration = Duration::from_secs(30);

/// After this many files in a row without an answer it is not the files. Each may have cost twice
/// [`LIMIT`].
const GIVE_UP_AFTER: u32 = 16;

/// The most memory the process may take for itself.
#[cfg(target_os = "linux")]
const MEMORY: u64 = 8 << 30;

/// The most a [`Reply`] without its pixels may be.
const REPLY_BYTES: u64 = 64 << 10;

/// What is asked of the process. The name is its second argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Question {
    /// Read the HEIC on standard input.
    Read,
    /// Say what there is to read one with.
    Look,
}

impl Question {
    const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Look => "look",
        }
    }
}

/// What the process answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Reply {
    /// Four bytes for each pixel follow.
    Pixels { width: u32, height: u32 },
    /// The decoders gave none.
    Refused { unsupported: bool, reason: String },
    /// What there is to read a HEIC with.
    Found(Found),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Found {
    hardware: bool,
    ffmpeg: Result<String, String>,
    library: Option<PathBuf>,
    /// Looked for where there is no `library`.
    unfit: Option<UnfitFfmpeg>,
}

/// How to start the process, and how it went so far.
#[derive(Debug)]
pub struct Helper {
    program: PathBuf,
    arguments: Vec<OsString>,
    limit: Duration,
    found: OnceLock<Found>,
    /// Whether the graphics card's driver failed at a file that FFmpeg read.
    without_hardware: AtomicBool,
    /// How many files in a row the process gave no answer for.
    unanswered: AtomicU32,
    turned_away: AtomicBool,
}

static HELPER: OnceLock<Helper> = OnceLock::new();

impl Helper {
    /// A helper that runs `program` with `arguments` and the question's name, and gives it `limit`
    /// for each file, and more for a large one.
    #[must_use]
    pub fn new(program: PathBuf, arguments: Vec<OsString>, limit: Duration) -> Self {
        Self {
            program,
            arguments,
            limit,
            found: OnceLock::new(),
            without_hardware: AtomicBool::new(false),
            unanswered: AtomicU32::new(0),
            turned_away: AtomicBool::new(false),
        }
    }

    fn found(&self) -> &Found {
        self.found.get_or_init(|| {
            let found = match self.ask(Question::Look, &[], self.limit) {
                Ok((Reply::Found(found), _)) => found,
                Ok((reply, _)) => nothing(format!("the check answered {reply:?}")),
                Err(reason) => nothing(reason),
            };
            tracing::info!(
                hardware = found.hardware,
                ffmpeg = ?found.ffmpeg,
                library = ?found.library,
                "decoder: looked for what reads a HEIC"
            );
            found
        })
    }

    fn has_given_up(&self) -> bool {
        self.unanswered.load(Ordering::Relaxed) >= GIVE_UP_AFTER
    }

    /// Whether a HEIC can be read.
    fn reads(&self) -> bool {
        let found = self.found();
        (found.hardware || found.ffmpeg.is_ok()) && !self.has_given_up()
    }

    /// Note that a HEIC was left without a picture because nothing reads it.
    fn turn_away(&self) {
        self.turned_away.store(true, Ordering::Relaxed);
    }

    fn report(&self) -> HeicReport {
        let Found {
            hardware,
            ffmpeg,
            library,
            unfit,
        } = self.found().clone();
        HeicReport {
            hardware,
            ffmpeg_missing: ffmpeg.as_ref().err().cloned(),
            ffmpeg: ffmpeg.ok(),
            library,
            unfit,
            given_up: self.has_given_up(),
            place: Place::here(),
        }
    }

    fn decode(&self, bytes: &[u8]) -> Result<DecodedImage, MediaError> {
        let format = StillFormat::Heic;
        if !self.reads() {
            self.turn_away();
            return Err(UNSUPPORTED);
        }
        match self.ask(Question::Read, bytes, self.limit_for(bytes)) {
            Ok((Reply::Pixels { width, height }, rgba)) => {
                self.unanswered.store(0, Ordering::Relaxed);
                let image = RgbaImage {
                    width,
                    height,
                    rgba,
                };
                heic_still(bytes, image)
            }
            Ok((
                Reply::Refused {
                    unsupported,
                    reason,
                },
                _,
            )) => {
                self.unanswered.store(0, Ordering::Relaxed);
                tracing::warn!(unsupported, reason, "decoder: a HEIC was not read");
                Err(if unsupported {
                    UNSUPPORTED
                } else {
                    MediaError::Decode {
                        format,
                        detail: reason,
                    }
                })
            }
            Ok((Reply::Found(_), _)) => Err(MediaError::NoAnswer {
                format,
                detail: "the system's decoder answered something else".to_owned(),
            }),
            Err(detail) => {
                let in_a_row = self.unanswered.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    detail,
                    in_a_row,
                    "decoder: the system's decoder gave no answer"
                );
                if in_a_row == GIVE_UP_AFTER {
                    tracing::error!(in_a_row, "decoder: no HEIC is given to it any more");
                }
                Err(MediaError::NoAnswer { format, detail })
            }
        }
    }

    /// How long the process may take for the HEIC `bytes`.
    fn limit_for(&self, bytes: &[u8]) -> Duration {
        let pixels = probe_heic(bytes, "heic").map_or(0, |still| {
            let (width, height) = still.stored_dimensions;
            u64::from(width) * u64::from(height)
        });
        // The probe held them to the budget, so it is a small number.
        let times = u32::try_from(pixels.div_ceil(LARGE_PIXELS)).unwrap_or(1);
        self.limit * times.max(1)
    }

    /// Ask the process, and when it gives no answer ask another without the graphics card, whose
    /// driver may be what failed.
    fn ask(
        &self,
        question: Question,
        bytes: &[u8],
        limit: Duration,
    ) -> Result<(Reply, Vec<u8>), String> {
        let hardware = !self.without_hardware.load(Ordering::Relaxed)
            // Before the first answer there may be one.
            && self.found.get().is_none_or(|found| found.hardware);
        let first = match self.ask_once(question, bytes, limit, hardware) {
            Err(reason) if hardware => reason,
            answer => return answer,
        };
        let second = match self.ask_once(question, bytes, limit, false) {
            Ok(answer @ (Reply::Pixels { .. } | Reply::Found(_), _)) => {
                tracing::warn!(
                    reason = first,
                    "decoder: the graphics card is not used any more"
                );
                self.without_hardware.store(true, Ordering::Relaxed);
                return Ok(answer);
            }
            // The card may be all there is, or the file may be damaged. Neither says that the card
            // fails at others.
            Ok((Reply::Refused { reason, .. }, _)) | Err(reason) => reason,
        };
        tracing::warn!(
            first,
            second,
            "decoder: no answer, neither with the graphics card nor without it"
        );
        Err(first)
    }

    fn ask_once(
        &self,
        question: Question,
        bytes: &[u8],
        limit: Duration,
        hardware: bool,
    ) -> Result<(Reply, Vec<u8>), String> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.arguments)
            .arg(question.name())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // FFmpeg writes about damaged files there, and a full-screen terminal program is on it.
            .stderr(Stdio::null());
        if !hardware {
            // A driver that does not exist, so none is loaded.
            command.env("LIBVA_DRIVER_NAME", "none");
        }
        if let Some(folder) = std::env::var_os(FFMPEG_FOLDER).filter(|folder| !folder.is_empty()) {
            let mut folders = folder;
            if let Some(more) = std::env::var_os("LD_LIBRARY_PATH").filter(|it| !it.is_empty()) {
                folders.push(":");
                folders.push(more);
            }
            command.env("LD_LIBRARY_PATH", folders);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("the process to read it with did not start: {error}"))?;
        let answer = exchange(&mut child, bytes, limit);
        let ended = end(child);
        answer.map_err(|error| match error {
            Silence::TooLate => format!("no answer in {} seconds", limit.as_secs_f32()),
            Silence::Broken(error) => match ended {
                Some(status) => format!("the process that read it ended early ({status}): {error}"),
                None => error.to_string(),
            },
        })
    }
}

/// What is found when the process does not say.
fn nothing(reason: String) -> Found {
    Found {
        hardware: false,
        ffmpeg: Err(reason),
        library: None,
        unfit: None,
    }
}

/// Why a process gave no answer.
enum Silence {
    TooLate,
    Broken(io::Error),
}

/// Give `child` the file and take its answer. The threads own all they use, so one that is stuck with
/// the process holds up nobody.
fn exchange(child: &mut Child, bytes: &[u8], limit: Duration) -> Result<(Reply, Vec<u8>), Silence> {
    let gone = || Silence::Broken(io::Error::from(io::ErrorKind::BrokenPipe));
    let mut stdin = child.stdin.take().ok_or_else(gone)?;
    let stdout = child.stdout.take().ok_or_else(gone)?;
    let bytes: Arc<[u8]> = bytes.into();
    let (said, heard) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("heic-in".to_owned())
        .spawn(move || {
            // One that ends early breaks the pipe, and what it says or does not say tells why.
            drop(stdin.write_all(&bytes));
        })
        .and_then(|_| {
            std::thread::Builder::new()
                .name("heic-out".to_owned())
                .spawn(move || drop(said.send(read_reply(stdout))))
        });
    spawned.map_err(Silence::Broken)?;
    match heard.recv_timeout(limit) {
        Ok(answer) => answer.map_err(Silence::Broken),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(Silence::TooLate),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(gone()),
    }
}

/// End `child` and say how it had ended, if it had by itself or does at once.
fn end(mut child: Child) -> Option<std::process::ExitStatus> {
    if let Err(error) = child.kill() {
        tracing::debug!(%error, "decoder: the process could not be ended");
    }
    // Killed, it is gone in no time, unless it waits for a driver.
    for _ in 0..50 {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    tracing::warn!(pid = child.id(), "decoder: the process does not end");
    let reaper = std::thread::Builder::new().name("heic-end".to_owned());
    drop(reaper.spawn(move || drop(child.wait())));
    None
}

fn read_reply(mut from: impl Read) -> io::Result<(Reply, Vec<u8>)> {
    let reply =
        ciborium::from_reader(from.by_ref().take(REPLY_BYTES)).map_err(|error| match error {
            ciborium::de::Error::Io(error) => error,
            error => io::Error::new(io::ErrorKind::InvalidData, error.to_string()),
        })?;
    let mut pixels = Vec::new();
    if let Reply::Pixels { width, height } = reply {
        let count = u64::from(width) * u64::from(height);
        if count > MAX_DECODE_PIXELS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("it gave {width} x {height} pixels"),
            ));
        }
        from.take(count * 4).read_to_end(&mut pixels)?;
        if pixels.len() as u64 != count * 4 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok((reply, pixels))
}

/// Be the process that was asked, if this is one, and else be ready to start one.
pub(super) fn start() {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().is_some_and(|first| first == ARGUMENT) {
        let question = arguments.next();
        let look = question.is_some_and(|name| name == Question::Look.name());
        restrict();
        let done = answer(look, io::stdin().lock(), io::stdout().lock());
        // The program that asked ends this one, so a driver's clean-up at exit does not matter.
        std::process::exit(i32::from(done.is_err()));
    }
    if std::env::var_os(SWITCH).is_some_and(|value| value == "off") {
        return;
    }
    install(Helper::new(this_program(), vec![ARGUMENT.into()], LIMIT));
}

/// The program that runs, also after an update has replaced its file.
fn this_program() -> PathBuf {
    if cfg!(target_os = "linux") {
        return PathBuf::from("/proc/self/exe");
    }
    std::env::current_exe().unwrap_or_default()
}

pub(super) fn install(helper: Helper) {
    if HELPER.set(helper).is_err() {
        tracing::warn!("decoder: it was started twice");
    }
}

/// Give up what a decoder does not need. What the system refuses is left as it is.
fn restrict() {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Resource, Rlimit, Signal};
        let limit = |resource, most| {
            let limit = Rlimit {
                current: Some(most),
                maximum: Some(most),
            };
            rustix::process::setrlimit(resource, limit)
        };
        let done = limit(Resource::Core, 0)
            .and(limit(Resource::Data, MEMORY))
            .and(rustix::process::set_parent_process_death_signal(Some(
                Signal::KILL,
            )));
        if let Err(error) = done {
            tracing::debug!(%error, "decoder: a limit was not set");
        }
    }
}

fn answer(look: bool, mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let (reply, pixels) = if look {
        let decoders = heic_decoders();
        let library = loaded("libavcodec.so");
        let unfit = match library {
            Some(_) => None,
            None => ffmpeg::unfit(&ffmpeg::folders()),
        };
        let found = Found {
            hardware: decoders.hardware,
            ffmpeg: decoders.ffmpeg,
            library,
            unfit,
        };
        (Reply::Found(found), Vec::new())
    } else {
        let mut bytes = Vec::new();
        from.read_to_end(&mut bytes)?;
        match read_heic_pixels(&bytes) {
            Ok(image) => {
                let RgbaImage { width, height, .. } = image;
                (Reply::Pixels { width, height }, image.rgba)
            }
            Err(HeicRefusal {
                unsupported,
                mut reason,
            }) => {
                reason.truncate(reason.floor_char_boundary(2_000));
                (
                    Reply::Refused {
                        unsupported,
                        reason,
                    },
                    Vec::new(),
                )
            }
        }
    };
    ciborium::into_writer(&reply, &mut to).map_err(|error| io::Error::other(error.to_string()))?;
    to.write_all(&pixels)?;
    to.flush()
}

/// The file of the library called `name` that this process has loaded.
fn loaded(name: &str) -> Option<PathBuf> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    let mut paths = maps
        .lines()
        .filter_map(|line| line.find('/').map(|at| &line[at..]));
    paths
        .find(|path| {
            path.rsplit('/')
                .next()
                .is_some_and(|it| it.starts_with(name))
        })
        .map(PathBuf::from)
}

pub(super) fn is_heic(bytes: &[u8], ext: &str) -> bool {
    StillFormat::detect(bytes, ext) == Some(StillFormat::Heic)
}

pub(super) fn reads() -> bool {
    HELPER.get().is_some_and(Helper::reads)
}

/// Note that a HEIC was left without a picture, if that is because nothing reads one.
pub(super) fn turn_away() {
    if let Some(helper) = HELPER.get().filter(|helper| !helper.reads()) {
        helper.turn_away();
    }
}

pub(super) fn report() -> Option<HeicReport> {
    HELPER.get().map(Helper::report)
}

pub(super) fn turned_away() -> Option<HeicReport> {
    let helper = HELPER.get()?;
    let turned_away = helper.turned_away.load(Ordering::Relaxed);
    turned_away.then(|| helper.report())
}

const UNSUPPORTED: MediaError = MediaError::UnsupportedFormat {
    format: StillFormat::Heic,
    op: FormatOp::Decode,
};

pub(super) fn probe(bytes: &[u8], ext: &str) -> Result<MediaMetadata, MediaError> {
    if !reads() {
        return Err(UNSUPPORTED);
    }
    probe_heic(bytes, ext)
}

pub(super) fn decode(bytes: &[u8], ext: &str) -> Result<DecodedImage, MediaError> {
    let helper = HELPER.get().ok_or(UNSUPPORTED)?;
    if helper.reads() {
        // Refused here, a file that is past the budget costs no process.
        probe_heic(bytes, ext)?;
    }
    helper.decode(bytes)
}

#[cfg(test)]
mod tests;
