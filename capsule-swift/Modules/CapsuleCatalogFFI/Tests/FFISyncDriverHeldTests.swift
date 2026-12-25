@testable import CapsuleCatalogFFI
import Foundation
import Testing

extension FFISyncDriverFixture {
    /// The verdict of an entry whose epoch key is not here.
    private static let noKey = FfiSyncApplyOutcome.pending(reason: "AmkNotYetLocal")

    /// An entry the driver fetches and opens.
    private static func openedEntry(_ asset: String, _ record: Data) -> FfiFeedEntry {
        entry(asset, record: record, kind: .updated, metadata: true)
    }

    @Suite("FFISyncDriver — an entry that waits is held, and the rest of the feed syncs")
    struct FFISyncDriverHeldTests {
        @Test(
            "one photo this device has no key of stops neither its page nor the next, costs no fetch, and is listed",
            arguments: [
                (.pending(reason: "AmkNotYetLocal"), .keyNotHeld),
                (.pending(reason: "NotAdmitted"), .notAdmitted),
                (.quarantined(reason: "UnknownAlbum", detail: "album"), .keyNotHeld),
                (.quarantined(reason: "Rejected.WrongEpoch", detail: nil), .keyNotHeld),
            ] as [(FfiSyncApplyOutcome, FFIUnreadableState)]
        )
        func theRestSyncs(verdict: FfiSyncApplyOutcome, listed: FFIUnreadableState) async throws {
            let verbs = ScriptedVerbs(
                pages: [
                    .success(page([openedEntry(assetB, Data([1])), openedEntry(assetA, Data([2]))], next: Data([1]), more: true)),
                    .success(page([openedEntry(assetC, Data([3]))], next: Data([2]))),
                ],
                waiting: [Data([1]): verdict]
            )
            let store = MemoryStore()

            let drain = try await driver(verbs, store: store, sink: DrainSink()).sync()

            #expect(drain.applied == 2)
            #expect(drain.waiting == 1)
            #expect(drain.quarantined == 0)
            #expect(drain.unreadable == [assetB: listed])
            #expect(verbs.opens.map(\.manifest) == [Data([2]), Data([3])])
            #expect(verbs.fetches.count == 4)
            #expect(store.state?.position == Data([2]))
            #expect(store.state?.held[assetB]?.map(\.manifestCbor) == [Data([1])])
        }

        @Test("a waiting photo stays listed by every sync after a relaunch, and applies once its key is here")
        func judgedAgainUntilItsKeyArrives() async throws {
            let verbs = ScriptedVerbs(pages: [.success(page([openedEntry(assetA, Data([1]))], next: Data([1])))], waiting: [Data([1]): noKey])
            let store = MemoryStore()
            let catalog = RecordingCatalog()

            _ = try await driver(verbs, store: store, sink: DrainSink()).sync()
            let relaunched = driver(verbs, store: store, catalog: catalog, sink: DrainSink())
            let idle = try await relaunched.sync()

            #expect(idle.unreadable == [assetA: .keyNotHeld])
            #expect(idle.waiting == 0)
            #expect(verbs.fetches.isEmpty)
            #expect(catalog.writes.isEmpty)

            verbs.arrive(Data([1]))
            let arrived = try await relaunched.sync()

            #expect(arrived.applied == 1)
            #expect(arrived.unreadable.isEmpty)
            #expect(catalog.writes.count == 1)
            #expect(store.state?.held.isEmpty == true)
            #expect(store.state?.heads == [assetA: FFIPurgeDelivery.headHash(Data([1]))])
        }

        @Test("an original whose key is found missing only when it is opened is held too")
        func missingFileKeyIsHeld() async throws {
            let verbs = ScriptedVerbs(
                pages: [.success(page([openedEntry(assetA, Data([1])), openedEntry(assetA, Data([2]))], next: Data([1])))],
                openings: [Data([1]): .undecryptable(facts: facts(Data([1]), metadata: metadataFacts), state: .keyNotHeld)]
            )
            let store = MemoryStore()
            let catalog = RecordingCatalog()

            let drain = try await driver(verbs, store: store, catalog: catalog, sink: DrainSink()).sync()

            // The later entry of the photo applied, so the earlier one is let go of.
            #expect(drain.waiting == 1)
            #expect(drain.applied == 1)
            #expect(drain.unreadable.isEmpty)
            #expect(catalog.writes.count == 1)
            #expect(store.state?.held.isEmpty == true)
        }

        @Test("an entry refused while an earlier one of its photo waits is held behind it, and both apply in order")
        func laterEntriesWaitInOrder() async throws {
            let forged = FfiOpenedOriginal.refused(outcome: .quarantined(reason: "Rejected.ForgedChain", detail: nil))
            let verbs = ScriptedVerbs(
                pages: [.success(page([openedEntry(assetA, Data([1])), openedEntry(assetA, Data([2]))], next: Data([1])))],
                waiting: [Data([1]): noKey],
                openings: [Data([2]): forged]
            )
            let store = MemoryStore()
            let subject = driver(verbs, store: store, sink: DrainSink())

            let drain = try await subject.sync()

            #expect(drain.waiting == 2)
            #expect(drain.quarantined == 0)
            #expect(store.state?.held[assetA]?.map(\.manifestCbor) == [Data([1]), Data([2])])

            verbs.arrive(Data([1]))
            verbs.arrive(Data([2]))
            let arrived = try await subject.sync()

            #expect(arrived.applied == 2)
            #expect(verbs.opens.last?.localChainHead == FFIPurgeDelivery.headHash(Data([1])))
            #expect(store.state?.held.isEmpty == true)
        }

        @Test("a held entry that is refused once it can be judged is let go of, and counted")
        func refusedAfterItWaited() async throws {
            let verbs = ScriptedVerbs(pages: [.success(page([openedEntry(assetA, Data([1]))], next: Data([1])))], waiting: [Data([1]): noKey])
            let store = MemoryStore()
            let subject = driver(verbs, store: store, sink: DrainSink())

            _ = try await subject.sync()
            verbs.arrive(Data([1]), opening: .undecryptable(facts: facts(Data([1]), metadata: metadataFacts), state: .sealedBad))
            let judged = try await subject.sync()

            #expect(judged.quarantined == 1)
            #expect(judged.unreadable == [assetA: .sealedBad])
            #expect(store.state?.held.isEmpty == true)
        }

        @Test("a held entry whose fetch fails stays held, and the drain and its pages stand")
        func failedFetchKeepsItHeld() async throws {
            let verbs = ScriptedVerbs(
                pages: [.success(page([openedEntry(assetA, Data([1]))], next: Data([1])))],
                waiting: [Data([1]): noKey],
                metadataFailure: FfiError.Fetch(code: nil, detail: "unreachable")
            )
            let store = MemoryStore()
            let subject = driver(verbs, store: store, sink: DrainSink())

            _ = try await subject.sync()
            verbs.arrive(Data([1]))
            let drain = try await subject.sync()

            #expect(drain.unreadable == [assetA: .keyNotHeld])
            #expect(store.state?.position == Data([1]))
            #expect(store.state?.held[assetA]?.count == 1)
        }

        @Test("a held entry whose metadata blob a later edit replaced stops no later one, and is let go of once that applies")
        func replacedMetadataStopsNoLaterEntry() async throws {
            let edit = entry(assetA, record: Data([2]), kind: .updated, metadata: true, metadataAddress: Data(originalHash.utf8))
            let verbs = ScriptedVerbs(
                pages: [.success(page([openedEntry(assetA, Data([1]))], next: Data([1]))), .success(page([edit], next: Data([2])))],
                waiting: [Data([1]): noKey, Data([2]): noKey],
                metadataFailure: FfiError.Fetch(code: FFISyncDriver.blobGoneCode, detail: "gone")
            )
            let store = MemoryStore()
            let subject = driver(verbs, store: store, sink: DrainSink())
            _ = try await subject.sync()
            _ = try await subject.sync()
            verbs.arrive(Data([1]))
            #expect(try await subject.sync().unreadable == [assetA: .keyNotHeld])
            #expect(store.state?.held[assetA]?.count == 2)
            verbs.arrive(Data([2]))
            let arrived = try await subject.sync()
            #expect(arrived.applied == 1)
            #expect(arrived.unreadable.isEmpty)
            #expect(store.state?.held.isEmpty == true)
        }

        @Test("a waiting tombstone is held until its window closes, and then passed")
        func tombstoneWaitsUntilItsWindowCloses() async throws {
            let closed = ScriptedVerbs(
                pages: [.success(page([tombstone(assetA, record: Data([1]))], next: Data([1])))],
                waiting: [Data([1]): noKey],
                closedWindows: [Data([1])]
            )
            let passed = try await driver(closed, sink: DrainSink()).sync()
            #expect(passed.skipped == 1)
            #expect(passed.unreadable.isEmpty)

            let open = ScriptedVerbs(
                pages: [.success(page([tombstone(assetA, record: Data([1]))], next: Data([1])))],
                waiting: [Data([1]): noKey]
            )
            let held = try await driver(open, sink: DrainSink()).sync()
            #expect(held.waiting == 1)
            #expect(open.historyFetches.isEmpty)
        }

        @Test("a resync lets go of no entry it does not serve again before that is judged")
        func resyncLeavesTheHeldEntryToBeJudged() async throws {
            let held = FFIHeldEntry(openedEntry(assetA, Data([1])), waitsFor: .keyNotHeld)
            let verbs = ScriptedVerbs(
                pages: [.success(page([openedEntry(assetA, Data([2]))], next: Data([2]), resyncing: true))],
                waiting: [Data([1]): noKey]
            )
            let store = MemoryStore(FFISyncState(position: Data([1]), held: [assetA: [held]]))

            let drain = try await driver(verbs, store: store, sink: DrainSink()).sync()

            #expect(drain.applied == 1)
            #expect(drain.unreadable == [assetA: .keyNotHeld])
            #expect(store.state?.held[assetA] == [held])
        }

        @Test("a held entry comes back from the state file as the feed served it")
        func heldEntrySurvivesTheStateFile() throws {
            let served = openedEntry(assetA, Data([1]))
            let file = FFISyncStateFile(url: stagingDirectory().appending(path: "state.json"))
            var state = FFISyncState(position: Data([1]))
            state.hold(served, of: assetA, waitsFor: .keyNotHeld)
            try file.save(state)

            let loaded = try #require(try file.load())

            #expect(loaded == state)
            #expect(loaded.held[assetA]?.first?.entry == served)
        }
    }
}
