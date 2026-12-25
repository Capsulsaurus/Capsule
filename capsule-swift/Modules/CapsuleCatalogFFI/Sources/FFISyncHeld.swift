import Foundation

// MARK: - FFIHeldEntry

/// A feed entry that waits: this device lacks its album, the key of its epoch
/// or a writer's admission. The feed does not list it again by itself, so it is
/// kept as it was served, its derivatives aside, and judged again by each drain.
struct FFIHeldEntry: Codable, Equatable, Sendable {
    /// The feed's kind of change.
    enum Change: String, Codable {
        case created
        case updated
        case deleted
    }

    /// The original the entry names.
    struct Original: Codable, Equatable {
        let ciphertextHash: String
        let role: String
        let size: UInt64
    }

    let albumID: Data
    let syncSeq: UInt64
    let protocolVersion: String
    let change: Change
    let assetID: Data
    let manifestCbor: Data
    let metadataBlob: Data
    let original: Original?
    let originalHeld: Bool
    let changedAt: String
    let retentionSecs: UInt64?
    /// What it waits for, as of the last time it was judged.
    let waitsFor: FFIUnreadableState

    init(_ entry: FfiFeedEntry, waitsFor: FFIUnreadableState) {
        albumID = entry.albumId
        syncSeq = entry.syncSeq
        protocolVersion = entry.protocolVersion
        change = switch entry.kind {
        case .created: .created
        case .updated: .updated
        case .deleted: .deleted
        }
        assetID = entry.assetId
        manifestCbor = entry.manifestCbor
        metadataBlob = entry.metadataBlob
        original = entry.blobs.original.map { Original(ciphertextHash: $0.ciphertextHash, role: $0.role, size: $0.size) }
        originalHeld = entry.originalHeld
        changedAt = entry.changedAt
        retentionSecs = entry.retentionSecs
        self.waitsFor = waitsFor
    }

    /// The entry as the feed served it, without its derivatives.
    var entry: FfiFeedEntry {
        let kind: FfiChangeKind = switch change {
        case .created: .created
        case .updated: .updated
        case .deleted: .deleted
        }
        return FfiFeedEntry(
            albumId: albumID,
            syncSeq: syncSeq,
            protocolVersion: protocolVersion,
            kind: kind,
            assetId: assetID,
            manifestCbor: manifestCbor,
            metadataBlob: metadataBlob,
            blobs: FfiBlobManifest(
                original: original.map { FfiBlobRef(ciphertextHash: $0.ciphertextHash, role: $0.role, size: $0.size) },
                derivatives: []
            ),
            originalHeld: originalHeld,
            changedAt: changedAt,
            retentionSecs: retentionSecs
        )
    }
}

// MARK: - Holding entries

extension FFISyncState {
    /// Every asset this device cannot read, and why. For one with an entry
    /// that waits, that is what it waits for.
    var notReadable: [String: FFIUnreadableState] {
        unreadable.merging(held.compactMapValues { $0.first?.waitsFor }) { _, waiting in waiting }
    }

    /// Hold `entry` behind what is held of its asset, or in its own place when
    /// it is held already.
    mutating func hold(_ entry: FfiFeedEntry, of key: String, waitsFor state: FFIUnreadableState) {
        let next = FFIHeldEntry(entry, waitsFor: state)
        var entries = held[key] ?? []
        if let place = entries.firstIndex(where: { $0.manifestCbor == next.manifestCbor }) {
            entries[place] = next
        } else {
            entries.append(next)
        }
        held[key] = entries
    }

    /// Let go of the first entry held of the asset `key`.
    mutating func letGoOfFirst(of key: String) {
        guard let entries = held[key] else { return }
        held[key] = entries.count > 1 ? Array(entries.dropFirst()) : nil
    }
}
