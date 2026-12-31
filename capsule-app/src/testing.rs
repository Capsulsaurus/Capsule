//! A library for the unit tests of this crate.

use std::path::{Path, PathBuf};

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::domain::StackType;
use capsule_core::sidecar::{StackMembership, StackRole};
use capsule_library::lifecycle::Workspace;
use tempfile::TempDir;
use uuid::Uuid;

pub(crate) const PASSPHRASE: &str = "correct horse";

const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

/// A scratch directory: the library, and files to import beside it.
pub(crate) struct Scratch(TempDir);

impl Scratch {
    pub(crate) fn new() -> Self {
        Self(TempDir::new().expect("a scratch directory"))
    }

    pub(crate) fn library(&self) -> PathBuf {
        self.0.path().join("library")
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// A file that is a photo by its name and first bytes, and whose content is its name.
    pub(crate) fn photo(&self, name: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("a folder");
        let bytes = [b"\xFF\xD8\xFF\xD9 ", name.as_bytes()].concat();
        std::fs::write(&path, bytes).expect("a photo");
        path
    }

    /// The library, made with its default album.
    pub(crate) fn create(&self) -> Workspace {
        let root = self.library();
        std::fs::create_dir_all(&root).expect("the library directory");
        let mut ws = Workspace::create_with_params(&root, PASSPHRASE.as_bytes(), FAST)
            .expect("a library is made");
        let album = ws.default_album_id();
        ws.create_album_with_id(album, "Imports").expect("an album");
        ws
    }

    pub(crate) fn open(&self) -> Workspace {
        open(&self.library())
    }

    /// The library with `count` photos, in the order they were imported.
    pub(crate) fn with_photos(&self, count: usize) -> (Workspace, Vec<Uuid>) {
        let mut ws = self.create();
        let album = ws.default_album_id();
        let import = |n| {
            let photo = self.photo(&format!("photo-{n}.jpg"));
            ws.import_asset(album, &photo).expect("an import")
        };
        let ids = (0..count).map(import).collect();
        (ws, ids)
    }
}

/// A PNG of one colour.
pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("encode a PNG");
    bytes.into_inner()
}

pub(crate) fn open(library: &Path) -> Workspace {
    Workspace::open(library, PASSPHRASE.as_bytes(), FAST).expect("the library opens")
}

/// Make a burst of `members`, the first of them its cover.
pub(crate) fn burst(ws: &mut Workspace, members: &[Uuid]) -> Uuid {
    let stack_id = Uuid::now_v7();
    for (at, id) in members.iter().enumerate() {
        let role = if at == 0 {
            StackRole::Primary
        } else {
            StackRole::Member
        };
        let membership = StackMembership {
            stack_id,
            stack_type: StackType::Burst,
            role,
            member_index: u32::try_from(at).ok(),
            unknown: Default::default(),
        };
        ws.set_stack_membership(id, Some(membership))
            .expect("a stack");
    }
    stack_id
}

/// Make the library's index refuse every change of `asset`, or of any photo, from now on.
pub(crate) fn break_index(scratch: &Scratch, asset: Option<Uuid>) {
    let index = scratch.library().join("index/library.sqlite");
    let when = asset.map_or(String::new(), |id| format!("WHEN NEW.uuid = '{id}'"));
    let trigger = |verb: &str| {
        format!(
            "CREATE TRIGGER refuse_{verb} BEFORE {verb} ON assets {when}
             BEGIN SELECT RAISE(ABORT, 'the disk is full'); END;"
        )
    };
    let sql = [trigger("INSERT"), trigger("UPDATE")].concat();
    let index = rusqlite::Connection::open(index).unwrap();
    index.execute_batch(&sql).unwrap();
}

/// Undo [`break_index`].
pub(crate) fn mend_index(scratch: &Scratch) {
    let index = scratch.library().join("index/library.sqlite");
    let index = rusqlite::Connection::open(index).unwrap();
    let sql = "DROP TRIGGER refuse_INSERT; DROP TRIGGER refuse_UPDATE;";
    index.execute_batch(sql).unwrap();
}
