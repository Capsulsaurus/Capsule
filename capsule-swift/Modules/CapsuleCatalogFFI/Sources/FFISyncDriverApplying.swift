import CapsuleFoundation
import Foundation
import os

/// The sync driver's log, the same category ``FFISyncDriver``'s drain logs to.
private let syncLog = Logger(subsystem: CapsuleLog.subsystem, category: "sync-driver")

// MARK: - Applying entries

/// What ``FFISyncDriver`` does with each entry of a page, and with the ones it
/// holds because they wait for something.
extension FFISyncDriver {
    /// Resolve one entry of the feed, and hold it when it waits. An entry that
    /// applied lets go of what is held of its asset, as the feed served that
    /// before it; a resync serves in another order, so there the held ones are
    /// left to be judged. One refused while an earlier entry of its asset waits
    /// is held behind that one: it may follow it.
    func apply(_ entry: FfiFeedEntry, into fold: inout PageFold, heldIDs: inout [String: String]) async throws {
        guard let key = FFIPurgeDelivery.feedKey(entry.assetId) else {
            syncLog.debug("feed entry names no asset id this library uses")
            fold.tally.skipped += 1
            return
        }
        fold.listed.insert(key)
        if fold.known.insert(key).inserted {
            fold.tally.newlyIndexed.append(key)
        }
        guard !entry.manifestCbor.isEmpty else {
            syncLog.debug("entry of \(key, privacy: .public) carries no record")
            fold.tally.skipped += 1
            return
        }
        switch try await resolve(entry, key: key, into: &fold, heldIDs: &heldIDs) {
        case .verified:
            if !fold.isResyncing { fold.state.held[key] = nil }
        case let .waiting(state):
            fold.state.hold(entry, of: key, waitsFor: state)
            fold.tally.waiting += 1
        case let .refused(unreadable):
            if let earlier = fold.state.held[key]?.first {
                fold.state.hold(entry, of: key, waitsFor: earlier.waitsFor)
                fold.tally.waiting += 1
            } else {
                fold.refuse(key, unreadable)
            }
        case .passed:
            break
        }
    }

    /// Judge every held entry again, those of one asset in the feed's order up
    /// to the first that still waits, and keep what came of it. A failure of
    /// one asset, such as a fetch cut off, is logged and leaves its entries
    /// held: it stops neither the others nor the drain, whose pages are kept.
    func judgeHeldAgain(into tally: inout FFISyncDrain, heldIDs: inout [String: String]) async throws {
        guard let kept = state, !kept.held.isEmpty else { return }
        var fold = PageFold(state: kept, known: [])
        for key in kept.held.keys.sorted() where !Task.isCancelled {
            do {
                try await judgeAgain(key, into: &fold, heldIDs: &heldIDs)
            } catch {
                syncLog.error(
                    "held entry of \(key, privacy: .public) not judged, kept for the next sync: \(String(describing: error), privacy: .public)"
                )
            }
        }
        if fold.state != kept {
            try store.save(fold.state)
            state = fold.state
        }
        tally.add(fold.tally)
        tally.unreadable = fold.state.notReadable
        syncLog.debug("held entries judged again: \(fold.state.held.count, privacy: .public) assets still wait")
        try Task.checkCancellation()
    }

    /// ``judgeHeldAgain(into:heldIDs:)`` for the entries of the asset `key`.
    /// One the server no longer serves the blobs of, as a later edit replaced
    /// them, stays held with those after it until one of these applies.
    private func judgeAgain(_ key: String, into fold: inout PageFold, heldIDs: inout [String: String]) async throws {
        var kept = 0
        while let next = fold.state.held[key]?.dropFirst(kept).first {
            let resolution: EntryResolution
            do {
                resolution = try await resolve(next.entry, key: key, into: &fold, heldIDs: &heldIDs)
            } catch let FfiError.Fetch(code, detail) where code == Self.blobGoneCode {
                syncLog.info("held entry of \(key, privacy: .public) is no longer served: \(detail, privacy: .public)")
                kept += 1
                continue
            }
            switch resolution {
            case let .waiting(state):
                fold.state.hold(next.entry, of: key, waitsFor: state)
                return
            case .refused where kept > 0, .passed where kept > 0:
                kept += 1
                continue
            case let .refused(unreadable):
                fold.refuse(key, unreadable)
            case .verified, .passed:
                break
            }
            fold.state.held[key]?.removeFirst(kept)
            kept = 0
            fold.state.letGoOfFirst(of: key)
        }
    }

    /// Judge one entry against the head this device holds for its asset, and
    /// apply it when it is not level. An asset the workspace adopts while it
    /// is applied joins `heldIDs`: the adoption is the workspace's own write,
    /// kept whether or not the page is.
    private func resolve(
        _ entry: FfiFeedEntry,
        key: String,
        into fold: inout PageFold,
        heldIDs: inout [String: String]
    ) async throws -> EntryResolution {
        let record = FFIPurgeDelivery.headHash(entry.manifestCbor)
        let applied = fold.state.heads[key]
        let own = try heldIDs[key].map { try FFIPurgeDelivery.headHash(verbs.provenanceHead(assetId: $0)) }
        if record == applied || record == own {
            syncLog.trace("entry of \(key, privacy: .public) is level with the head held here")
            fold.state.heads[key] = record
            fold.state.unreadable[key] = nil
            fold.tally.level += 1
            return .verified
        }
        let verdict: SyncVerdict?
        switch try await judge(entry, key: key, held: heldIDs[key] != nil, localChainHead: applied ?? own) {
        case .awaitingOriginal:
            fold.tally.awaitingOriginal += 1
            return .passed
        case let .judged(judged):
            verdict = judged
        }
        guard let verdict else {
            fold.tally.skipped += 1
            return .passed
        }
        defer {
            if let plaintext = verdict.plaintext { removeStaged(plaintext) }
        }
        if case let .applied(facts) = verdict.outcome, facts.adopted {
            heldIDs[key] = facts.assetId
        }
        return try await settle(verdict, key: key, into: &fold)
    }

    /// Fold the chokepoint's verdict on the entry of `key` into the page,
    /// writing an applied one into the catalog first.
    private func settle(_ verdict: SyncVerdict, key: String, into fold: inout PageFold) async throws -> EntryResolution {
        if let state = verdict.waitsFor {
            syncLog.info("entry of \(key, privacy: .public) held: it waits, \(state.rawValue, privacy: .public)")
            return .waiting(state)
        }
        switch verdict.outcome {
        case let .applied(facts):
            let write = try await catalog.write(facts, original: verdict.plaintext)
            syncLog.debug(
                "entry of \(key, privacy: .public) applied: \(facts.action, privacy: .public), catalog \(String(describing: write), privacy: .public)"
            )
            fold.state.heads[key] = facts.provenanceHead
            fold.state.unreadable[key] = nil
            fold.tally.applied += 1
            return .verified
        case .pending:
            // Never reached: every pending verdict names what it waits for.
            return .waiting(.keyNotHeld)
        case let .quarantined(reason, detail):
            syncLog.warning(
                "entry of \(key, privacy: .public) quarantined: \(reason, privacy: .public) \(detail ?? "", privacy: .public)"
            )
            return .refused(verdict.unreadable)
        }
    }
}

/// What came of judging one entry.
private enum EntryResolution {
    /// It applied, or it is the head held here.
    case verified
    /// It cannot be judged or opened until something arrives.
    case waiting(FFIUnreadableState)
    /// It was refused, and why its asset cannot be read when that is the reason.
    case refused(FFIUnreadableState?)
    /// It was passed without a verdict.
    case passed
}

/// The effect of one page, or of judging the held entries, while its entries
/// are applied.
struct PageFold {
    var state: FFISyncState
    /// The assets listed before this page or earlier in it.
    var known: Set<String>
    /// Whether the page is of a feed read again from its start.
    var isResyncing = false
    /// The assets this page lists.
    var listed: Set<String> = []
    var tally = FFISyncDrain()

    /// Count an entry of `key` that was refused for good, and list its asset
    /// when it cannot be read.
    mutating func refuse(_ key: String, _ unreadable: FFIUnreadableState?) {
        if let unreadable { state.unreadable[key] = unreadable }
        tally.quarantined += 1
    }
}
