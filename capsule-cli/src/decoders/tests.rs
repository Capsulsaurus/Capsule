use capsule_library::decoder::Place;

use super::*;

fn report(hardware: bool, ffmpeg: Option<&str>, library: Option<&str>) -> HeicReport {
    HeicReport {
        hardware,
        ffmpeg: ffmpeg.map(str::to_owned),
        ffmpeg_missing: ffmpeg.is_none().then(|| "no such file".to_owned()),
        library: library.map(PathBuf::from),
        unfit: None,
        given_up: false,
        place: Place {
            system: "Fedora Linux 45 (Toolbx Container Image)".to_owned(),
            container: Some("fedora-toolbox-45".to_owned()),
        },
    }
}

fn rendered(report: &HeicReport) -> String {
    render(&DecodersReport {
        heic: Some(report.into()),
        file: None,
    })
}

#[test]
fn a_decoder_is_named_with_the_place_it_is_in() {
    let library = "/usr/lib64/ffmpeg/libavcodec.so.63";
    let found = report(false, Some("libavcodec 63.1.103"), Some(library));
    assert_eq!(
        rendered(&found),
        "HEIC photos: Capsule can read them here.\n  Where:         the container \
         'fedora-toolbox-45', Fedora Linux 45 (Toolbx Container Image)\n  Graphics card: no HEVC \
         decoder found (VAAPI)\n  FFmpeg:        libavcodec 63.1.103, \
         /usr/lib64/ffmpeg/libavcodec.so.63\n"
    );
}

/// An FFmpeg without HEVC, which Fedora's own is, is told from none at all: the one is to be
/// replaced and the other installed.
#[test]
fn what_is_missing_is_said_once_with_where_and_what_was_found() {
    let without = report(false, None, Some("/usr/lib64/libavcodec.so.63"));
    let none = report(false, None, None);
    let said = notice(&without);
    assert!(said.contains("the container 'fedora-toolbox-45'"), "{said}");
    assert!(
        said.contains("/usr/lib64/libavcodec.so.63 has no HEVC decoder"),
        "{said}"
    );
    assert!(said.contains("/guides/troubleshooting/#heic"), "{said}");
    assert!(notice(&none).contains("no libavcodec.so.61, .62 or .63"));
    assert!(rendered(&none).starts_with("HEIC photos: nothing here reads them."));

    let mut old = report(false, None, None);
    old.unfit = Some(UnfitFfmpeg {
        library: "/usr/lib/x86_64-linux-gnu/libavcodec.so.60".into(),
        version: 6,
    });
    let said = notice(&old);
    let named = "FFmpeg 6 is here (/usr/lib/x86_64-linux-gnu/libavcodec.so.60), and Capsule can use \
                 FFmpeg 7, 8 and 9";
    assert!(said.contains(named), "{said}");
    assert!(
        said.contains("stores the photos themselves safely"),
        "{said}"
    );

    let mut stopped = report(true, Some("9"), None);
    stopped.given_up = true;
    assert!(notice(&stopped).contains("stopped at many"));
    assert!(rendered(&stopped).starts_with("HEIC photos: nothing here reads them."));
}

/// This process started no decoder, so a HEIC is what it cannot read, and a PNG is read as ever.
#[test]
fn a_file_that_is_not_read_is_a_failure_and_no_decoder_alone_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let heic = dir.path().join("a.heic");
    std::fs::write(&heic, b"\0\0\0\x18ftypheic\0\0\0\0mif1heic").unwrap();
    assert_eq!(
        look(None),
        DecodersReport {
            heic: None,
            file: None
        }
    );
    assert!(look(None).shortfall().is_none());
    let tried = look(Some(&heic));
    assert!(render(&tried).contains("not read: nothing here reads a HEIC"));
    assert!(tried.shortfall().is_some());
    assert!(
        look(Some(&dir.path().join("gone.jpg")))
            .shortfall()
            .is_some()
    );
}
