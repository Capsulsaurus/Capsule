use capsule_core::media::whole::Damage;
use capsule_library::import::Tried;

use super::*;

const fn recognised(support: Support, format: Option<&'static str>) -> Recognised {
    Recognised {
        support,
        format,
        name_differs: false,
    }
}

fn file(path: &str, recognised: Recognised) -> Inspected {
    Inspected {
        path: path.into(),
        bytes: 10,
        found: Found::File {
            recognised,
            tried: None,
        },
    }
}

fn inspection() -> Inspection {
    let jpeg = recognised(Support::MakesPreviews, Some("image/jpeg"));
    let mut files = vec![
        file("/s/a.jpg", jpeg),
        file(
            "/s/b.png",
            Recognised {
                name_differs: true,
                ..jpeg
            },
        ),
        file(
            "/s/clip.mp4",
            recognised(Support::NoDecoder, Some("video/mp4")),
        ),
        file(
            "/s/junk.jpg",
            recognised(Support::NameOnly, Some("image/jpeg")),
        ),
        file("/s/x.orf", recognised(Support::Unrecognised, None)),
    ];
    let pdf = recognised(Support::Unrecognised, None);
    files.extend((0..7).map(|n| file(&format!("/s/{n}.pdf"), pdf)));
    files.push(Inspected {
        path: "/s/a.jpg.xmp".into(),
        bytes: 4,
        found: Found::Sidecar,
    });
    Inspection {
        files,
        notes: vec![("/s/old".into(), ScanNote::Excluded)],
    }
}

#[test]
fn a_person_finds_every_file_without_a_preview_and_a_large_group_is_cut() {
    let report = InspectReport::new(inspection(), false);
    assert_eq!(
        report.render(false),
        "13 file(s) looked at.\n\
         Each was recognised by its start alone and nothing was decoded, so a damaged file or an odd \
         variant of a format does not show. '--decode' decodes them.\n\
         Makes previews: 2\n\
         \x20 image/jpeg: 2\n\
         Known, but nothing here decodes them: 1\n\
         \x20 video/mp4 (Capsule makes no previews of videos yet): 1\n\
         \x20   /s/clip.mp4\n\
         Photos or videos by their name alone. They do not start like one, and may be damaged: 1\n\
         \x20 image/jpeg: 1\n\
         \x20   /s/junk.jpg\n\
         Not recognised, so without previews: 8\n\
         \x20 .orf (by its name a photo or video): 1\n\
         \x20   /s/x.orf\n\
         \x20 .pdf: 7\n\
         \x20   /s/0.pdf\n\
         \x20   /s/1.pdf\n\
         \x20   /s/2.pdf\n\
         \x20   /s/3.pdf\n\
         \x20   /s/4.pdf\n\
         \x20   and 2 more; 'capsule inspect --all' names them\n\
         The name says another format than the start:\n\
         \x20 /s/b.png (image/jpeg)\n\
         1 go with a photo beside them, as XMP files do.\n\
         1 left out by --exclude.\n"
    );
    let all = report.render(true);
    assert!(all.contains("/s/6.pdf") && !all.contains("more;"), "{all}");
    assert!(report.shortfall().is_none());
}

#[test]
fn what_was_decoded_is_told_apart_from_what_was_recognised() {
    let mut cut = file(
        "/s/cut.jpg",
        recognised(Support::MakesPreviews, Some("image/jpeg")),
    );
    if let Found::File { tried, .. } = &mut cut.found {
        *tried = Some(Tried {
            decoded: Decoded::Failed("no more data".to_owned()),
            judgement: Judgement::Damaged(Damage::CutShort { missing: None }),
        });
    }
    let files = vec![cut];
    let report = InspectReport::new(
        Inspection {
            files,
            notes: Vec::new(),
        },
        true,
    );
    let text = report.render(false);
    assert!(
        text.contains("In a format that makes previews: 1, of which 1 did not decode\n"),
        "{text}"
    );
    assert!(
        text.contains("Did not decode:\n  /s/cut.jpg (no more data)\n"),
        "{text}"
    );
    assert!(
        text.contains("Damaged:\n  /s/cut.jpg (cut short: it ends inside its picture)\n"),
        "{text}"
    );
    assert_eq!((report.not_decoded, report.damaged), (1, 1));
}

/// Most formats are not judged, and "sound" would then be said of a file that is lost.
#[test]
fn a_file_that_does_not_decode_is_never_called_sound() {
    let verdict = |decoded, judgement| {
        let mut png = file(
            "/s/zeros.png",
            recognised(Support::MakesPreviews, Some("image/png")),
        );
        if let Found::File { tried, .. } = &mut png.found {
            *tried = Some(Tried { decoded, judgement });
        }
        let line = line(png);
        (line.verdict.unwrap(), line.verdict_reason)
    };
    let failed = || Decoded::Failed("a checksum is wrong".to_owned());
    let (told, reason) = verdict(failed(), Judgement::Sound);
    assert_eq!(told, FileVerdict::CannotTell);
    assert!(reason.unwrap().starts_with("it did not decode"));
    let cut = Judgement::Damaged(Damage::CutShort { missing: None });
    assert_eq!(verdict(failed(), cut).0, FileVerdict::Damaged);
    let whole = verdict(Decoded::Picture(1, 1), Judgement::Sound);
    assert_eq!(whole, (FileVerdict::Sound, None));
    // Where decoding proves something the library has said so.
    let of = |decoded| verdict(decoded, Judgement::NotChecked);
    let (told, reason) = of(Decoded::Picture(1, 1));
    assert_eq!(told, FileVerdict::NotChecked);
    assert!(reason.unwrap().contains("does not show every loss"));
    assert_eq!(of(Decoded::NotTried), (FileVerdict::NotChecked, None));
    assert_eq!(of(failed()).0, FileVerdict::CannotTell);
}

#[test]
fn a_folder_that_could_not_be_listed_is_a_shortfall() {
    let notes = vec![(
        "/s/locked".into(),
        ScanNote::UnreadableFolder("no".to_owned()),
    )];
    let files = Vec::new();
    let report = InspectReport::new(Inspection { files, notes }, false);
    assert_eq!(report.errors, 1);
    assert!(report.shortfall().is_some());
}
