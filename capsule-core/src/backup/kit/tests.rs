use super::*;

const USER: Uuid = Uuid::from_u128(1);

fn kit() -> RecoveryKit {
    let album = |id, fill| KitAlbum {
        album_id: Uuid::from_u128(id),
        generation: 3,
        sealed: vec![fill; 40],
    };
    let root = RootEscrow {
        blobs: RootBlobs {
            wrapped_master: (0..90).collect(),
            sealed_identity: (100..240).collect(),
        },
        write: None,
    };
    RecoveryKit::new(USER, root, vec![album(9, 1), album(4, 2)])
}

#[test]
fn the_file_reads_back_with_every_album() {
    let kit = kit();
    assert_eq!(kit.albums[0].album_id, Uuid::from_u128(4), "in order");
    assert_eq!(RecoveryKit::from_bytes(&kit.to_bytes()), Ok(kit.clone()));
    let contents = KitContents::read(&kit.to_bytes()).unwrap();
    assert_eq!(contents.blobs, kit.root.blobs);
    assert_eq!(contents.albums, Some(kit.albums));
}

#[test]
fn the_printed_part_reads_back_however_it_is_typed() {
    let kit = kit();
    let printed = kit.printed();
    let contents = KitContents::read(printed.as_bytes()).unwrap();
    assert_eq!((contents.user_id, contents.generation), (USER, 0));
    assert_eq!(contents.blobs, kit.root.blobs);
    assert_eq!(contents.albums, None, "the paper has no album keys");

    let mut typed = format!("{PRINTED_TITLE}\r\n\n");
    for line in printed.lines().skip(1) {
        let (number, rest) = line.split_once(' ').unwrap();
        let rest = rest
            .to_lowercase()
            .replace(' ', "")
            .replace('0', "o")
            .replace('1', "l");
        writeln!(typed, "  {number}   {rest}\r").unwrap();
    }
    assert_eq!(KitContents::read(typed.as_bytes()), Ok(contents));
}

#[test]
fn a_mistyped_line_is_named() {
    let printed = kit().printed();
    let lines: Vec<&str> = printed.lines().collect();
    // Line 3 of the kit, below the title, with one character changed.
    let last = lines[3].chars().last().unwrap();
    let other = if last == 'A' { 'B' } else { 'A' };
    let mistyped = printed.replacen(
        lines[3],
        &format!("{}{other}", &lines[3][..lines[3].len() - 1]),
        1,
    );
    assert_eq!(
        KitContents::read(mistyped.as_bytes()),
        Err(KitError::Line { line: 3 })
    );
    let skipped = printed.replacen(&format!("{}\n", lines[2]), "", 1);
    assert_eq!(
        KitContents::read(skipped.as_bytes()),
        Err(KitError::Line { line: 2 })
    );
    let cut = lines[..lines.len() - 1].join("\n");
    assert_eq!(KitContents::read(cut.as_bytes()), Err(KitError::Incomplete));
}

#[test]
fn another_file_or_a_newer_kit_is_told_apart() {
    assert_eq!(KitContents::read(b"hello"), Err(KitError::NotAKit));
    let mut newer = kit();
    newer.format = 2;
    assert_eq!(
        KitContents::read(&newer.to_bytes()),
        Err(KitError::Format { found: 2 })
    );
}
