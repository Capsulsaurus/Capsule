import Foundation

/// The on-disk directory layout of a Capsule-managed library.
///
/// A pure value type: every path is *computed* from ``root``, so the layout is
/// trivially testable and carries no I/O. It is the mobile adaptation of the
/// `capsule-docs` filesystem design — media partitioned by capture date, a
/// SQLite catalog migrated in place, a cache of thumbnails, and a trash:
///
/// ```
/// <root>/
///   media/{YYYY}/{YYYY-MM}/{uuid}.{ext}   — imported media files
///   media/{YYYY}/{YYYY-MM}/{uuid}.sidecar.cbor    — the paired sidecar
///   index/library.sqlite                  — the catalog (migrated in place)
///   index/thumbnails/                     — the thumbnail cache
///   .library/trash/                       — soft-deleted files
/// ```
///
/// Date partitioning uses the **UTC** calendar components of the capture date,
/// so a library stays portable across devices in different timezones.
public struct ManagedLibraryLayout: Sendable, Equatable {
    /// The library's root directory.
    public let root: URL

    public init(root: URL) {
        self.root = root
    }

    /// The default library root: `Application Support/CapsuleLibrary`.
    public static func defaultRoot() throws -> URL {
        let appSupport = try FileManager.default.url(
            for: .applicationSupportDirectory,
            in: .userDomainMask,
            appropriateFor: nil,
            create: false
        )
        return appSupport.appending(path: "CapsuleLibrary", directoryHint: .isDirectory)
    }

    /// The root of date-partitioned media storage.
    public var mediaDirectory: URL {
        root.appending(path: "media", directoryHint: .isDirectory)
    }

    /// The directory holding the rebuildable index.
    public var indexDirectory: URL {
        root.appending(path: "index", directoryHint: .isDirectory)
    }

    /// The SQLite catalog file: the workspace's own index, which the FFI
    /// lane's catalog reads, so the name is `capsule-library`'s.
    public var catalogFile: URL {
        indexDirectory.appending(path: "library.sqlite")
    }

    /// The thumbnail cache directory.
    public var thumbnailsDirectory: URL {
        indexDirectory.appending(path: "thumbnails", directoryHint: .isDirectory)
    }

    /// The trash directory for soft-deleted files.
    public var trashDirectory: URL {
        root
            .appending(path: ".library", directoryHint: .isDirectory)
            .appending(path: "trash", directoryHint: .isDirectory)
    }

    /// Every directory that must exist for the library to be usable — the set
    /// the store creates when initialising a fresh library.
    public var skeletonDirectories: [URL] {
        [mediaDirectory, indexDirectory, thumbnailsDirectory, trashDirectory]
    }

    /// The `media/{YYYY}/{YYYY-MM}` directory for a capture date.
    public func mediaDirectory(forCaptureDate date: Date) -> URL {
        let parts = Self.datePartition(for: date)
        return mediaDirectory
            .appending(path: parts.year, directoryHint: .isDirectory)
            .appending(path: parts.month, directoryHint: .isDirectory)
    }

    /// The ending the original of a file called `name` has in the library: its
    /// own in lowercase if that is 1 to 16 ASCII letters and digits, else `bin`.
    /// It is the rule of `original_ending` in `capsule-library`.
    public static func originalEnding(ofFileNamed name: String) -> String {
        let ending = (name as NSString).pathExtension
        let isPlain = ending.utf8.allSatisfy { byte in
            (UInt8(ascii: "0") ... UInt8(ascii: "9")).contains(byte)
                || (UInt8(ascii: "A") ... UInt8(ascii: "Z")).contains(byte)
                || (UInt8(ascii: "a") ... UInt8(ascii: "z")).contains(byte)
        }
        return (1 ... 16).contains(ending.utf8.count) && isPlain ? ending.lowercased() : "bin"
    }

    /// The media file path for an asset: `media/{YYYY}/{YYYY-MM}/{uuid}.{ext}`.
    public func mediaFile(uuid: String, fileExtension: String, captureDate: Date) -> URL {
        mediaDirectory(forCaptureDate: captureDate)
            .appending(path: uuid)
            .appendingPathExtension(fileExtension)
    }

    /// The sidecar file paired with an asset: `…/{uuid}.sidecar.cbor`. A name
    /// with one dot is always an original's.
    public func sidecarFile(uuid: String, captureDate: Date) -> URL {
        mediaDirectory(forCaptureDate: captureDate)
            .appending(path: uuid)
            .appendingPathExtension("sidecar").appendingPathExtension("cbor")
    }

    /// The sidecar paired with a given media file — its sibling, same stem.
    public func sidecarFile(forMediaFile mediaFile: URL) -> URL {
        mediaFile.deletingPathExtension().appendingPathExtension("sidecar").appendingPathExtension("cbor")
    }

    // MARK: - Date partitioning

    /// `YYYY` / `YYYY-MM` strings from a date's UTC calendar components.
    static func datePartition(for date: Date) -> (year: String, month: String) {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = .gmt
        let parts = calendar.dateComponents([.year, .month], from: date)
        let year = parts.year ?? 0
        let month = parts.month ?? 0
        return (
            year: String(format: "%04d", year),
            month: String(format: "%04d-%02d", year, month)
        )
    }
}
