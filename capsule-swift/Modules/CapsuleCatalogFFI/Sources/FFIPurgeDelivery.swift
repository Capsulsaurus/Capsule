import CapsuleCatalog
import CapsuleFoundation
import CryptoKit
import Foundation
import os

/// The purge delivery's log: one INFO line per delivery naming its asset and
/// what became of it, DEBUG for each feed page drained.
private let purgeLog = Logger(subsystem: CapsuleLog.subsystem, category: "purge-delivery")

// MARK: - FFIPurgeDelivery

/// The Rust-backed ``PurgeDelivering``: `FfiSession.deliverPurgeAtHash` with
/// the asset's head read off the sync feed.
///
/// The server never sees a `delete` for an asset it has not indexed, and the
/// evidence that it has is its own feed: the head passed with each delivery is
/// the record hash of the latest feed entry listing the asset (the SHA-256 of
/// its `manifest_cbor`, empty for an entry that carries none), or `nil` when
/// no entry lists it, which sends nothing and answers ``PurgeDelivery/held``.
/// Only that hash is kept per listed asset, as the CLI keeps it, so the heads
/// grow by 32 bytes per asset rather than by its record.
///
/// A purge whose kept chain's head is the head the feed lists has reached the
/// server already: it answers ``PurgeDelivery/delivered`` and sends nothing,
/// so the relaunch walk over every kept purge costs one feed drain and a
/// local read per purge rather than a request each.
///
/// The feed is drained, not sampled. The first delivery drains it from its
/// start; each later one resumes from the cursor the last drain ended at and
/// folds what changed since into the heads it kept, so every delivery reads
/// the head the server holds now at the cost of one page. Concurrent
/// deliveries share one drain, so two never fold the same page out of order.
/// The heads live in memory: a relaunch drains from the start again, and a
/// drain that fails keeps the cursor and heads from before it, so nothing it
/// read halfway is trusted.
///
/// The same drain serves ``LifecycleDelivering``: a live or trashed asset's
/// held `delete` or `trash-restore` goes through
/// `FfiSession.deliverLifecycleAtHash` with the head the feed lists and the
/// latest `changed_at` the drain saw, which floors the clock the session
/// judges a too-late restore by. An asset whose chain head
/// (`FfiWorkspace.provenanceHead`) the feed lists answers
/// ``LifecycleDelivery/delivered`` without a send.
public actor FFIPurgeDelivery: PurgeDelivering, LifecycleDelivering {
    /// Entries asked for per feed page.
    static let pageSize: UInt32 = 500

    private let verbs: any FFIPurgeDeliveryVerbs
    /// The feed position the last completed drain ended at, as the pull handed it back; empty
    /// before the first.
    private var cursor = Data()
    /// Every asset the feed has listed in the server's current sync epoch, by
    /// ``feedKey(_:)``, with the ``headHash(_:)`` of its latest entry's
    /// `manifest_cbor` (empty for one that carries none). A new epoch starts it
    /// over: the server may have lost a record it listed before.
    private var heads: [String: Data] = [:]
    /// The latest `changed_at` any drained entry carried, on the server's
    /// clock, with the text it was read from; `nil` before an entry with a
    /// readable one.
    private var latestChangedAt: ServerInstant?
    /// The drain in flight, which a concurrent delivery awaits rather than
    /// starting a second one.
    private var drain: Task<Void, any Error>?

    /// Deliver purges kept by `workspace` on `session`, against the server at
    /// `apiBaseURL` (`http[s]://host:port`, the root `syncPull` takes).
    public init(session: FfiSession, workspace: FfiWorkspace, apiBaseURL: String) {
        self.init(verbs: FFISessionPurgeVerbs(session: session, workspace: workspace, apiBaseURL: apiBaseURL))
    }

    /// Deliver through `verbs`. The seam tests drive.
    init(verbs: any FFIPurgeDeliveryVerbs) {
        self.verbs = verbs
    }

    /// Bring the feed's heads up to date, then send what the server lacks of
    /// `assetID`'s kept chain, or nothing when the feed already lists its head.
    ///
    /// - Throws: the feed read's error, before anything is sent; the
    ///   workspace's or the session's `FfiError` (a refused session, an asset
    ///   this workspace never purged).
    public func deliverPurge(assetID: String) async throws -> PurgeDelivery {
        try await drainFeed()
        // An id that is not a UUID is never listed, so it is held; the
        // session refuses it as a bad argument either way.
        let head = Self.feedKey(assetID).flatMap { heads[$0] }
        if let head, try isLevel(assetID: assetID, serverHeadHash: head) {
            purgeLog.debug("purge of \(assetID, privacy: .public) already delivered: the feed lists its head")
            return .delivered
        }
        purgeLog.debug(
            "delivering purge of \(assetID, privacy: .public), indexed=\(head != nil, privacy: .public)"
        )
        let outcome = try await verbs.deliverPurge(assetId: assetID, serverHeadHash: head)
        let delivery = PurgeDelivery(outcome)
        switch outcome {
        case .applied:
            purgeLog.info("purge of \(assetID, privacy: .public) applied")
        case .notIndexed:
            purgeLog.info("purge of \(assetID, privacy: .public) held: the feed does not list the asset")
        case let .restoreTooLate(retentionUntil):
            purgeLog.info(
                "purge of \(assetID, privacy: .public) withheld: a restore undoes a held delete whose window closed at \(retentionUntil, privacy: .public)"
            )
        case let .failed(kind, code, permanent, _, _, detail):
            purgeLog.error(
                "purge of \(assetID, privacy: .public) failed: kind=\(kind, privacy: .public) code=\(code ?? "none", privacy: .public) permanent=\(permanent, privacy: .public) \(detail, privacy: .public)"
            )
        }
        return delivery
    }

    // MARK: LifecycleDelivering

    /// Bring the feed's heads up to date, then send what the server lacks of
    /// the held asset `assetID`'s chain, or nothing when the feed already
    /// lists its head.
    ///
    /// - Throws: the feed read's error, before anything is sent; the
    ///   workspace's or the session's `FfiError` (a refused session, an asset
    ///   this workspace does not hold).
    public func deliverLifecycle(assetID: String) async throws -> LifecycleDelivery {
        try await drainFeed()
        let head = Self.feedKey(assetID).flatMap { heads[$0] }
        if let head, !head.isEmpty, try Self.headHash(verbs.provenanceHead(assetId: assetID)) == head {
            purgeLog.debug("records of \(assetID, privacy: .public) already delivered: the feed lists their head")
            return .delivered
        }
        let changedAt = latestChangedAt?.text
        purgeLog.debug(
            "delivering held records of \(assetID, privacy: .public), indexed=\(head != nil, privacy: .public) floor=\(changedAt ?? "none", privacy: .public)"
        )
        let outcome = try await verbs.deliverLifecycle(
            assetId: assetID,
            serverHeadHash: head,
            latestChangedAt: changedAt
        )
        switch outcome {
        case .applied:
            purgeLog.info("held records of \(assetID, privacy: .public) applied")
        case .notIndexed:
            purgeLog.info("records of \(assetID, privacy: .public) held: the feed does not list the asset")
        case let .restoreTooLate(retentionUntil):
            purgeLog.info(
                "records of \(assetID, privacy: .public) withheld: a restore undoes a held delete whose window closed at \(retentionUntil, privacy: .public)"
            )
        case let .failed(kind, code, permanent, _, _, detail):
            purgeLog.error(
                "records of \(assetID, privacy: .public) failed: kind=\(kind, privacy: .public) code=\(code ?? "none", privacy: .public) permanent=\(permanent, privacy: .public) \(detail, privacy: .public)"
            )
        }
        return LifecycleDelivery(outcome)
    }

    public func heldAssetIDs() async throws -> [String] {
        try verbs.assetIds()
    }

    /// Whether the server already holds the head of `assetID`'s kept chain:
    /// the feed's head is a record (not empty) and its hash is the hash of the
    /// chain's head, so nothing of it is left to send.
    private func isLevel(assetID: String, serverHeadHash: Data) throws -> Bool {
        guard !serverHeadHash.isEmpty, let kept = try verbs.purgedRecord(assetId: assetID) else { return false }
        return Self.headHash(kept) == serverHeadHash
    }

    public func purgedAssetIDs() async throws -> [String] {
        try verbs.purgedAssetIds()
    }

    // MARK: Feed

    /// Drain the feed from ``cursor`` to its end, joining the drain already in
    /// flight when there is one.
    private func drainFeed() async throws {
        if let drain {
            purgeLog.trace("joining the feed drain in flight")
            return try await drain.value
        }
        let task = Task { try await self.pullToEnd() }
        drain = task
        defer { drain = nil }
        try await task.value
    }

    /// Pull pages from ``cursor`` until the feed has no more, then commit the
    /// heads and cursor they lead to. A page that fails commits nothing.
    ///
    /// - Throws: the pull's error; ``FeedDrainError/cursorStalled`` for a page
    ///   that claims more while handing back the cursor it was asked from,
    ///   which would otherwise pull the same page forever.
    private func pullToEnd() async throws {
        var position = cursor
        var folded = heads
        var latest = latestChangedAt
        var pages = 0
        var entries = 0
        var resynced = false
        while true {
            let page = try await verbs.syncPull(state: position, pageSize: Self.pageSize)
            if page.resyncing, !resynced {
                purgeLog.info("the server moved this library to a new sync epoch; reading its heads again")
                folded = [:]
                resynced = true
            }
            pages += 1
            entries += page.entries.count
            for entry in page.entries {
                guard let key = Self.feedKey(entry.assetId) else {
                    purgeLog.debug("feed entry names no asset id this library uses")
                    continue
                }
                folded[key] = entry.manifestCbor.isEmpty ? Data() : Self.headHash(entry.manifestCbor)
                latest = ServerInstant.later(latest, ServerInstant(entry.changedAt))
            }
            purgeLog.debug("feed page \(pages): \(page.entries.count) entries, more=\(page.hasMore, privacy: .public)")
            guard page.hasMore else {
                position = page.nextState
                break
            }
            guard page.nextState != position else {
                purgeLog.error("feed drain stopped: a page claims more but did not advance the cursor")
                throw FeedDrainError.cursorStalled
            }
            position = page.nextState
        }
        cursor = position
        heads = folded
        latestChangedAt = latest
        purgeLog.debug("feed drained: \(pages) pages, \(entries) entries, \(folded.count) assets listed")
    }

    /// The record hash of a head given as its canonical CBOR: the SHA-256 of
    /// exactly those bytes, as the Rust core hashes a provenance record.
    static func headHash(_ record: Data) -> Data {
        Data(SHA256.hash(data: record))
    }

    /// The key an asset is listed under: its UUID in lowercase hyphenated
    /// form, which is how the workspace names a purged asset. `nil` for an id
    /// that is not a UUID, which names no asset of this workspace.
    static func feedKey(_ id: String) -> String? {
        UUID(uuidString: id).map { $0.uuidString.lowercased() }
    }

    /// ``feedKey(_:)`` of a feed entry's asset id, which the feed carries as
    /// the UTF-8 bytes of its UUID string.
    static func feedKey(_ id: Data) -> String? {
        String(data: id, encoding: .utf8).flatMap { feedKey($0) }
    }
}

/// A feed entry's `changed_at`: the instant it names on the server's clock,
/// and the RFC 3339 text it was read from, which is what the session is
/// handed so it parses the same instant itself.
struct ServerInstant: Sendable, Equatable {
    let date: Date
    let text: String

    /// `nil` for text that is not an RFC 3339 timestamp, which floors
    /// nothing: the session then judges by this device's clock alone.
    init?(_ text: String) {
        guard let date = Self.parse(text) else { return nil }
        self.date = date
        self.text = text
    }

    /// The later of two instants, either of which may be missing.
    static func later(_ lhs: ServerInstant?, _ rhs: ServerInstant?) -> ServerInstant? {
        guard let lhs else { return rhs }
        guard let rhs else { return lhs }
        return rhs.date > lhs.date ? rhs : lhs
    }

    /// Parse RFC 3339 text. The fractional second, which the server writes
    /// to the microsecond and formatters disagree on past the millisecond, is
    /// split off and added back.
    static func parse(_ text: String) -> Date? {
        var whole = text
        var fraction: TimeInterval = 0
        if let dot = text.firstIndex(of: ".") {
            let digits = text[text.index(after: dot)...].prefix(while: \.isNumber)
            guard !digits.isEmpty, let value = TimeInterval("0.\(digits)") else { return nil }
            fraction = value
            whole = String(text[..<dot]) + String(text[digits.endIndex...])
        }
        return ISO8601DateFormatter().date(from: whole)?.addingTimeInterval(fraction)
    }
}

/// Why a feed drain stopped before the feed's end.
enum FeedDrainError: Error, Equatable {
    /// A page claimed more entries but handed back the cursor it was pulled
    /// from.
    case cursorStalled
}

// MARK: - Outcomes

extension PurgeDelivery {
    /// The delivery a session's lifecycle op outcome names: an applied op (or
    /// a replay) is delivered, an unindexed asset is held, and a failure keeps
    /// the session's judgement of whether a resend can only be refused again.
    /// A kept chain whose too-late restore the session withheld is held too:
    /// nothing was sent and nothing was refused, and the next walk judges it
    /// the same way without a request.
    init(_ outcome: FfiLifecycleOpOutcome) {
        switch outcome {
        case .applied: self = .delivered
        case .notIndexed, .restoreTooLate: self = .held
        case let .failed(_, _, permanent, _, _, _): self = .failed(permanent: permanent)
        }
    }
}

extension LifecycleDelivery {
    /// The delivery a session's lifecycle op outcome names: as
    /// ``PurgeDelivery/init(_:)``, except that a too-late restore the session
    /// withheld is reported as such, with the window that closed.
    init(_ outcome: FfiLifecycleOpOutcome) {
        switch outcome {
        case .applied: self = .delivered
        case .notIndexed: self = .held
        case let .restoreTooLate(retentionUntil): self = .withheld(retentionUntil: retentionUntil)
        case let .failed(_, _, permanent, _, _, _): self = .failed(permanent: permanent)
        }
    }
}
