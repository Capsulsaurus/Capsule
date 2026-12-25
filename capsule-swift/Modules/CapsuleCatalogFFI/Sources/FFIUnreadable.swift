import CapsuleFoundation
import Foundation
import os

/// The sync driver's log, the same category ``FFISyncDriver``'s drain logs to.
private let syncLog = Logger(subsystem: CapsuleLog.subsystem, category: "sync-driver")

// MARK: - FFIUnreadableState

/// Why an asset the feed lists cannot be read on this device: one of the six
/// states a sealed blob that will not open is in, or a disagreement about its
/// address. The raw values are the ones the command line's `--json` reports.
public enum FFIUnreadableState: String, Codable, Sendable, Equatable, CaseIterable {
    /// The copy is damaged: another one is needed.
    case corrupt
    /// It needs a newer version of Capsule.
    case unsupported
    /// It is not the blob its record describes: only its author can repair it.
    case badStructure = "bad_structure"
    /// Its key is not on this device yet.
    case keyNotHeld = "key_not_held"
    /// The key held for it is another one.
    case wrongKey = "wrong_key"
    /// Its author sealed it badly: only its author can repair it.
    case sealedBad = "sealed_bad"
    /// The server signed a receipt for its address and serves other bytes
    /// under it. The bytes are kept as evidence.
    case addressDisagreement = "address_disagreement"

    init(_ state: FfiUnreadable) {
        switch state {
        case .corrupt: self = .corrupt
        case .unsupported: self = .unsupported
        case .badStructure: self = .badStructure
        case .keyNotHeld: self = .keyNotHeld
        case .wrongKey: self = .wrongKey
        case .sealedBad: self = .sealedBad
        }
    }

    /// The state the chokepoint's quarantine `reason` names, or `nil` for a
    /// refusal that is not about a blob's bytes.
    init?(quarantineReason reason: String) {
        switch reason {
        case "Binding.BlobHashMismatch", "Binding.Unreadable.Corrupt", "Rejected.CiphertextHashMismatch": self = .corrupt
        case "Binding.Unreadable.Unsupported": self = .unsupported
        case "Binding.Unreadable.BadStructure": self = .badStructure
        case "Binding.Unreadable.KeyNotHeld": self = .keyNotHeld
        case "Binding.Unreadable.WrongKey": self = .wrongKey
        case "Binding.Unreadable.SealedBad": self = .sealedBad
        default: return nil
        }
    }
}

// MARK: - Bytes under a disputed address

extension FFISyncDriver {
    /// The extension of a staged file whose bytes are not the ones a custody
    /// receipt names for its address. No drain removes one.
    static let disagreeingExtension = "disagrees"

    /// Keep the ciphertext at `staged` beside itself, as evidence of an
    /// address disagreement. An earlier one for the same address stays, and
    /// `staged` is then left for the caller to remove.
    func keepDisagreeing(_ staged: URL) throws {
        let kept = staged.appendingPathExtension(Self.disagreeingExtension)
        guard !FileManager.default.fileExists(atPath: kept.path) else {
            syncLog.debug("bytes that disagree with \(staged.lastPathComponent, privacy: .public) are already kept")
            return
        }
        try FileManager.default.moveItem(at: staged, to: kept)
        syncLog.error("bytes that disagree with their receipt kept as \(kept.lastPathComponent, privacy: .public)")
    }
}
