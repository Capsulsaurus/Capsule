@testable import CapsuleCatalogFFI
import Foundation
import Testing

extension FFISyncDriverFixture {
    @Suite("FFISyncDriver — an asset this device cannot read is listed, and nothing of it is lost")
    struct FFISyncDriverUnreadableTests {
        private static let heldHead = FFIPurgeDelivery.headHash(Data([0]))

        /// A page listing one record of ``assetA`` that names a metadata blob.
        private static func onePage(_ record: Data) -> Result<FfiSyncPage, any Error> {
            .success(page([entry(assetA, record: record, kind: .updated, metadata: true)], next: record))
        }

        private static func undecryptable(_ state: FfiUnreadable) -> FfiOpenedOriginal {
            .undecryptable(facts: facts(Data([1]), metadata: metadataFacts), state: state)
        }

        @Test(
            "an unreadable original is listed with its state, and the version held here stays as it is",
            arguments: [
                (FfiUnreadable.corrupt, FFIUnreadableState.corrupt),
                (.unsupported, .unsupported),
                (.badStructure, .badStructure),
                (.wrongKey, .wrongKey),
                (.sealedBad, .sealedBad),
            ]
        )
        func unreadableOriginalIsListed(state: FfiUnreadable, listed: FFIUnreadableState) async throws {
            let verbs = ScriptedVerbs(
                pages: [Self.onePage(Data([1]))],
                openings: [Data([1]): Self.undecryptable(state)],
                chainHeads: [assetA: Data([0])]
            )
            let catalog = RecordingCatalog()
            let store = MemoryStore(FFISyncState(heads: [assetA: Self.heldHead]))
            let staging = stagingDirectory()
            let sink = DrainSink()

            let drain = try await driver(verbs, store: store, catalog: catalog, staging: staging, sink: sink).sync()

            #expect(drain.unreadable == [assetA: listed])
            #expect(drain.quarantined == 1)
            #expect(await sink.drains == [drain])
            #expect(store.state?.unreadable == [assetA: listed])
            #expect(store.state?.heads == [assetA: Self.heldHead])
            #expect(store.state?.position == Data([1]))
            #expect(catalog.writes.isEmpty)
            #expect(try leftovers(in: staging).isEmpty)
        }

        @Test(
            "a refusal about a blob's bytes is listed, and any other is not",
            arguments: [
                ("Binding.Unreadable.Corrupt", FFIUnreadableState.corrupt),
                ("Binding.BlobHashMismatch", .corrupt),
                ("Rejected.CiphertextHashMismatch", .corrupt),
                ("Binding.Unreadable.Unsupported", .unsupported),
                ("Binding.Unreadable.BadStructure", .badStructure),
                ("Binding.Unreadable.KeyNotHeld", .keyNotHeld),
                ("Binding.Unreadable.WrongKey", .wrongKey),
                ("Binding.Unreadable.SealedBad", .sealedBad),
                ("Rejected.ForgedChain", nil),
            ] as [(String, FFIUnreadableState?)]
        )
        func refusalIsListedByItsReason(reason: String, listed: FFIUnreadableState?) async throws {
            let verbs = ScriptedVerbs(
                pages: [Self.onePage(Data([1]))],
                openings: [Data([1]): .refused(outcome: .quarantined(reason: reason, detail: nil))]
            )

            let drain = try await driver(verbs, sink: DrainSink()).sync()

            #expect(drain.unreadable[assetA] == listed)
            #expect(drain.quarantined == 1)
        }

        @Test("an original whose key is not here yet stops the drain, so the next sync tries it again")
        func missingKeyIsPending() async throws {
            let verbs = ScriptedVerbs(
                pages: [Self.onePage(Data([1]))],
                openings: [Data([1]): Self.undecryptable(.keyNotHeld)]
            )
            let catalog = RecordingCatalog()
            let store = MemoryStore()

            await #expect(throws: FFISyncError.pending(assetID: assetA, reason: SyncVerdict.keyNotHeldReason)) {
                try await driver(verbs, store: store, catalog: catalog, sink: DrainSink()).sync()
            }

            #expect(store.saves == 0)
            #expect(catalog.writes.isEmpty)
        }

        @Test("bytes that disagree with a receipt are listed and kept, also by the drains after")
        func disagreeingBytesAreKept() async throws {
            let verbs = ScriptedVerbs(
                pages: [Self.onePage(Data([1]))],
                openings: [Data([1]): .addressDisagreement(assetId: assetA, expected: originalHash)]
            )
            let catalog = RecordingCatalog()
            let staging = stagingDirectory()
            let subject = driver(verbs, catalog: catalog, staging: staging, sink: DrainSink())

            let first = try await subject.sync()
            let second = try await subject.sync()

            #expect(first.unreadable == [assetA: .addressDisagreement])
            #expect(second.unreadable == first.unreadable)
            #expect(catalog.writes.isEmpty)
            let kept = try leftovers(in: staging)
            #expect(kept.map(\.lastPathComponent) == ["\(originalHash).\(FFISyncDriver.disagreeingExtension)"])
            #expect(try kept.map { try Data(contentsOf: $0) } == [Data(originalHash.utf8)])
        }

        @Test("an unreadable asset stays listed across drains until an entry of it applies")
        func listedUntilAnEntryApplies() async throws {
            let verbs = ScriptedVerbs(
                pages: [Self.onePage(Data([1]))],
                openings: [Data([1]): Self.undecryptable(.sealedBad)]
            )
            let store = MemoryStore()

            _ = try await driver(verbs, store: store, sink: DrainSink()).sync()
            let relaunched = driver(verbs, store: store, sink: DrainSink())
            let idle = try await relaunched.sync()
            verbs.enqueue([Self.onePage(Data([2]))])
            let repaired = try await relaunched.sync()

            #expect(idle.unreadable == [assetA: .sealedBad])
            #expect(repaired.applied == 1)
            #expect(repaired.unreadable.isEmpty)
            #expect(store.state?.unreadable.isEmpty == true)
        }

        @Test("the state file keeps the list, and one saved before there was a list loads with none")
        func stateFileKeepsTheList() throws {
            let url = stagingDirectory().appending(path: "state.json")
            let file = FFISyncStateFile(url: url)
            let state = FFISyncState(position: Data([1]), heads: [assetA: Data([3])], unreadable: [assetB: .wrongKey])
            try file.save(state)
            #expect(try file.load() == state)

            try Data(#"{"position":"AQ==","reannounceDue":true,"heads":{}}"#.utf8).write(to: url)
            #expect(try file.load() == FFISyncState(position: Data([1]), reannounceDue: true))
        }
    }
}
