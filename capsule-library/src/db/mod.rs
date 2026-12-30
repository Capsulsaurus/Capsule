pub(crate) mod album_order;
pub(crate) mod driver;
pub(crate) mod edit_columns;
pub(crate) mod location;
pub(crate) mod migrate;
pub(crate) mod place_name;
pub(crate) mod rows;
pub(crate) mod schema;
pub(crate) mod search;
pub(crate) mod upload_guard;
pub(crate) mod vector;

pub use album_order::{AlbumRecency, album_creation_secs};
pub use driver::DatabaseDriver;
pub use location::LocationRow;
pub use migrate::{Applied, MigrationError, Outcome as MigrationOutcome};
pub use place_name::StoredPlace;
pub(crate) use place_name::{CELL_LEVEL, NameEntry, NameKey};
pub use rows::{
    AlbumRow, AssetRow, AssetStackRow, AssetTagRow, AttachedHash, CachedRepresentationRow,
    StackMemberRow,
};
pub use vector::{
    EmbeddingInsert, EmbeddingProvenance, EmbeddingRecord, KnnHit, VectorIndex, VectorIndexError,
    VectorTableSpec,
};
