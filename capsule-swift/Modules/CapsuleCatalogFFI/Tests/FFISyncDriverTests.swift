@testable import CapsuleCatalogFFI
import Foundation
import Testing

extension FFISyncDriverFixture {
    @Suite("FFISyncDriver — the managed lane's sync over a persisted cursor")
    struct FFISyncDriverTests {
        @Test("a drain across pages hands over exactly the assets the feed newly listed, and keeps the last cursor")
        func handsOverNewlyListedAssets() async throws {
            let verbs = ScriptedVerbs(pages: [
                .success(page([entry(assetA, record: Data([1]))], next: Data([1]), more: true)),
                .success(page([entry(assetB, record: Data([2])), entry(assetA, record: Data([3]), kind: .updated)], next: Data([2]))),
            ])
            let store = MemoryStore()
            let sink = DrainSink()

            let drain = try await driver(verbs, store: store, sink: sink).sync()

            #expect(drain.newlyIndexed == [assetA, assetB])
            #expect(drain.pages == 2)
            #expect(drain.applied == 3)
            #expect(verbs.cursors == [Data(), Data([1])])
            #expect(store.state?.position == Data([2]))
            #expect(store.state?.heads[assetA] == FFIPurgeDelivery.headHash(Data([3])))
            #expect(await sink.drains == [drain])
        }

        @Test("an applied entry's head is the local chain head its asset's next entry is applied with")
        func chainsTheAppliedHead() async throws {
            let verbs = ScriptedVerbs(
                pages: [.success(page([entry(assetA, record: Data([1])), entry(assetA, record: Data([2]), kind: .updated)], next: Data([1])))],
                chainHeads: [assetA: Data([0])]
            )

            try await driver(verbs, sink: DrainSink()).sync()

            #expect(verbs.applies.map(\.localChainHead) == [FFIPurgeDelivery.headHash(Data([0])), FFIPurgeDelivery.headHash(Data([1]))])
            #expect(verbs.applies.allSatisfy { $0.ciphertext == Data(originalHash.utf8) })
        }

        @Test("a later drain that lists nothing new hands over an empty list")
        func emptyWhenNothingIsNew() async throws {
            let verbs = ScriptedVerbs(pages: [.success(page([entry(assetA, record: Data([1]))], next: Data([1])))])
            let sink = DrainSink()
            let subject = driver(verbs, sink: sink)
            try await subject.sync()
            verbs.enqueue([.success(page([entry(assetA, record: Data([2]), kind: .updated)], next: Data([2])))])

            let second = try await subject.sync()

            #expect(second.newlyIndexed.isEmpty)
            #expect(second.applied == 1)
            #expect(verbs.cursors == [Data(), Data([1])])
            #expect(await sink.drains.map(\.newlyIndexed) == [[assetA], []])
        }

        @Test("an asset with a kept head is not newly listed after a relaunch")
        func keptHeadsAreNotNew() async throws {
            let kept = FFISyncState(position: Data([7]), heads: [assetA: FFIPurgeDelivery.headHash(Data([1]))])
            let verbs = ScriptedVerbs(pages: [
                .success(page([entry(assetA, record: Data([2]), kind: .updated), entry(assetB, record: Data([3]))], next: Data([8]))),
            ])

            let drain = try await driver(verbs, store: MemoryStore(kept), sink: DrainSink()).sync()

            #expect(verbs.cursors == [Data([7])])
            #expect(drain.newlyIndexed == [assetB])
            #expect(verbs.opens.first?.localChainHead == FFIPurgeDelivery.headHash(Data([1])))
        }

        @Test("a failed page keeps the cursor and heads from before it, and hands over what the kept pages listed")
        func failedPageKeepsTheCursor() async throws {
            let verbs = ScriptedVerbs(pages: [
                .success(page([entry(assetA, record: Data([1]))], next: Data([1]), more: true)),
                .failure(FfiError.Sync(code: nil, detail: "unreachable")),
            ])
            let store = MemoryStore()
            let sink = DrainSink()
            let subject = driver(verbs, store: store, sink: sink)

            await #expect(throws: FfiError.self) { try await subject.sync() }

            #expect(store.state?.position == Data([1]))
            #expect(await sink.drains.map(\.newlyIndexed) == [[assetA]])

            verbs.enqueue([.success(page([entry(assetB, record: Data([2]))], next: Data([2])))])
            let retry = try await subject.sync()

            #expect(verbs.cursors.last == Data([1]))
            #expect(retry.newlyIndexed == [assetB])
        }

        @Test("a page whose apply fails partway is not kept, and lists nothing as indexed")
        func failedApplyKeepsNothingOfItsPage() async {
            let entries = [entry(assetA, record: Data([1]), kind: .updated), entry(assetB, record: Data([2]), metadata: true)]
            let verbs = ScriptedVerbs(
                pages: [.success(page(entries, next: Data([1])))],
                chainHeads: [assetA: Data([0])],
                metadataFailure: FfiError.Fetch(code: nil, detail: "unreachable")
            )
            let store = MemoryStore()
            let sink = DrainSink()

            await #expect(throws: FfiError.self) {
                try await driver(verbs, store: store, sink: sink).sync()
            }

            #expect(verbs.applies.count == 1)

            #expect(store.state == nil)
            #expect(store.saves == 0)
            #expect(await sink.drains == [FFISyncDrain()])
        }

        @Test("an entry level with the workspace's own chain head is neither fetched nor applied, but is newly listed")
        func ownHeadIsLevel() async throws {
            let ownRecord = Data([9])
            let verbs = ScriptedVerbs(
                pages: [.success(page([entry(assetA, record: ownRecord)], next: Data([1])))],
                chainHeads: [assetA: ownRecord]
            )

            let drain = try await driver(verbs, sink: DrainSink()).sync()

            #expect(drain.level == 1)
            #expect(drain.newlyIndexed == [assetA])
            #expect(verbs.fetches.isEmpty)
            #expect(verbs.applies.isEmpty)
        }

        @Test("a quarantined entry is passed and its page kept; an entry awaiting its original is not applied")
        func quarantineAndAwaitingPass() async throws {
            let entries = [entry(assetA, record: Data([1]), metadata: true), entry(assetB, record: Data([2]), metadata: true, held: false)]
            let verbs = ScriptedVerbs(
                pages: [.success(page(entries, next: Data([1])))],
                openings: [Data([1]): .refused(outcome: .quarantined(reason: "Rejected.ForgedChain", detail: nil))]
            )
            let store = MemoryStore()
            let catalog = RecordingCatalog()

            let drain = try await driver(verbs, store: store, catalog: catalog, sink: DrainSink()).sync()

            #expect(catalog.writes.isEmpty)
            #expect(drain.quarantined == 1)
            #expect(drain.awaitingOriginal == 1)
            #expect(drain.newlyIndexed == [assetA, assetB])
            #expect(verbs.opens.count == 1)
            #expect(store.state?.position == Data([1]))
            #expect(store.state?.heads.isEmpty == true)
        }

        @Test("an entry naming a metadata blob is opened with the blob's fetched bytes")
        func fetchesTheMetadataBlob() async throws {
            let verbs = ScriptedVerbs(pages: [.success(page([entry(assetA, record: Data([1]), metadata: true)], next: Data([1])))])

            try await driver(verbs, sink: DrainSink()).sync()

            #expect(verbs.fetches == [metadataHash, originalHash])
            #expect(verbs.opens.first?.metadata == Data(metadataHash.utf8))
            #expect(verbs.opens.first?.ciphertext == Data(originalHash.utf8))
            #expect(verbs.applies.isEmpty)
        }

        @Test("an applied entry with metadata hands the catalog its facts and the verified plaintext, removed after")
        func writesAnOpenedEntry() async throws {
            let verbs = ScriptedVerbs(pages: [.success(page([entry(assetA, record: Data([1]), metadata: true)], next: Data([1])))])
            let catalog = RecordingCatalog()
            let store = MemoryStore()
            let staging = stagingDirectory()

            let drain = try await driver(verbs, store: store, catalog: catalog, staging: staging, sink: DrainSink()).sync()

            #expect(drain.applied == 1)
            #expect(catalog.writes.map(\.action) == ["create"])
            #expect(catalog.writes.first?.hasMetadata == true)
            #expect(catalog.writes.first?.original == plaintextBytes)
            #expect(store.state?.heads[assetA] == FFIPurgeDelivery.headHash(Data([1])))
            #expect(try leftovers(in: staging).isEmpty)
        }

        @Test("a held asset's applied delete is only verified, and the catalog is handed its facts with no original")
        func writesAVerifiedLifecycleEntry() async throws {
            let verbs = ScriptedVerbs(
                pages: [.success(page([entry(assetA, record: Data([1]), kind: .deleted)], next: Data([1])))],
                verdicts: [Data([1]): .applied(facts: facts(Data([1]), action: "delete"))],
                chainHeads: [assetA: Data([0])]
            )
            let catalog = RecordingCatalog()

            let drain = try await driver(verbs, catalog: catalog, sink: DrainSink()).sync()

            #expect(drain.applied == 1)
            #expect(verbs.opens.isEmpty)
            #expect(verbs.applies.count == 1)
            #expect(catalog.writes == [CatalogCall(action: "delete", hasMetadata: false, original: nil, originalPath: nil)])
        }

        @Test("an opened entry the chokepoint refuses is passed as its verdict and writes nothing")
        func refusedOpenWritesNothing() async throws {
            let verbs = ScriptedVerbs(
                pages: [.success(page([entry(assetA, record: Data([1]), metadata: true)], next: Data([1])))],
                openings: [Data([1]): .refused(outcome: .quarantined(reason: "Rejected.ForgedChain", detail: nil))]
            )
            let catalog = RecordingCatalog()
            let staging = stagingDirectory()

            let drain = try await driver(verbs, catalog: catalog, staging: staging, sink: DrainSink()).sync()

            #expect(drain.quarantined == 1)
            #expect(drain.applied == 0)
            #expect(catalog.writes.isEmpty)
            #expect(try leftovers(in: staging).isEmpty)
        }

        @Test(
            "an applied entry whose original does not open is quarantined and writes nothing",
            arguments: [
                FfiOpenedOriginal.undecryptable(facts: facts(Data([1]), metadata: metadataFacts), state: .sealedBad),
                FfiOpenedOriginal.digestMismatch(facts: facts(Data([1]), metadata: metadataFacts)),
            ]
        )
        func unopenedOriginalWritesNothing(opened: FfiOpenedOriginal) async throws {
            let verbs = ScriptedVerbs(
                pages: [.success(page([entry(assetA, record: Data([1]), metadata: true)], next: Data([1])))],
                openings: [Data([1]): opened]
            )
            let catalog = RecordingCatalog()
            let store = MemoryStore()

            let drain = try await driver(verbs, store: store, catalog: catalog, sink: DrainSink()).sync()

            #expect(drain.quarantined == 1)
            #expect(catalog.writes.isEmpty)
            #expect(store.state?.heads.isEmpty == true)
            #expect(store.state?.position == Data([1]))
        }

        @Test("a catalog write that fails keeps nothing of its page, and removes the staged plaintext")
        func failedWriteKeepsNothingOfItsPage() async throws {
            let verbs = ScriptedVerbs(pages: [.success(page([entry(assetA, record: Data([1]), metadata: true)], next: Data([1])))])
            let catalog = RecordingCatalog(failing: [assetA])
            let store = MemoryStore()
            let staging = stagingDirectory()

            await #expect(throws: FfiError.self) {
                try await driver(verbs, store: store, catalog: catalog, staging: staging, sink: DrainSink()).sync()
            }

            #expect(catalog.writes.count == 1)
            #expect(store.saves == 0)
            #expect(try leftovers(in: staging).isEmpty)
        }

        @Test("an entry whose metadata blob address is not a content address is skipped, fetching nothing")
        func malformedMetadataAddressIsSkipped() async throws {
            let verbs = ScriptedVerbs(
                pages: [
                    .success(page(
                        [entry(assetA, record: Data([1]), metadata: true, metadataAddress: Data("../../etc/passwd".utf8))],
                        next: Data([1])
                    )),
                ]
            )
            let store = MemoryStore()

            let drain = try await driver(verbs, store: store, sink: DrainSink()).sync()

            #expect(drain.skipped == 1)
            #expect(drain.applied == 0)
            #expect(verbs.fetches.isEmpty)
            #expect(verbs.historyFetches.isEmpty)
            #expect(verbs.opens.isEmpty)
            #expect(store.state?.position == Data([1]))
        }

        @Test("a metadata blob that cannot be fetched stops the drain before its page is kept, staging nothing")
        func failedMetadataFetchKeepsNothing() async throws {
            let verbs = ScriptedVerbs(
                pages: [.success(page([entry(assetA, record: Data([1]), metadata: true)], next: Data([1])))],
                metadataFailure: FfiError.Fetch(code: nil, detail: "blob exceeds the limit for a blob of unlisted size")
            )
            let store = MemoryStore()
            let staging = stagingDirectory()

            await #expect(throws: FfiError.self) {
                try await driver(verbs, store: store, staging: staging, sink: DrainSink()).sync()
            }

            #expect(store.saves == 0)
            #expect(verbs.fetches == [metadataHash])
            #expect(verbs.opens.isEmpty)
            #expect(try leftovers(in: staging).isEmpty)
        }
    }

    @Suite("FFISyncDriver — the persisted cursor and state across drains")
    struct FFISyncDriverCursorTests {
        @Test("a resync keeps the heads and re-announces at the feed's end, again after a failure")
        func resyncReannounces() async throws {
            let kept = FFISyncState(position: Data([7]), heads: [assetA: FFIPurgeDelivery.headHash(Data([1]))])
            let verbs = ScriptedVerbs(pages: [
                .success(page([entry(assetA, record: Data([1]))], next: Data([1]), more: true, resyncing: true)),
                .success(page([entry(assetC, record: Data([2]))], next: Data([2]), resyncing: true)),
            ])
            verbs.enqueueReannounce([.failure(FfiError.Sync(code: nil, detail: "unreachable"))])
            let store = MemoryStore(kept)
            let subject = driver(verbs, store: store, sink: DrainSink())

            let drain = try await subject.sync()

            #expect(drain.resynced)
            #expect(drain.level == 1)
            #expect(drain.newlyIndexed == [assetC])
            #expect(verbs.reannounces == 1)
            #expect(store.state?.reannounceDue == true)

            _ = try await subject.sync()
            #expect(verbs.reannounces == 2)
            #expect(store.state?.reannounceDue == false)

            _ = try await subject.sync()
            #expect(verbs.reannounces == 2)
        }

        @Test("a kept position this build cannot read starts the feed over, keeping the heads")
        func unreadablePositionStartsOver() async throws {
            let kept = FFISyncState(position: Data([7]), heads: [assetA: FFIPurgeDelivery.headHash(Data([1]))])
            let verbs = ScriptedVerbs(pages: [
                .failure(FfiError.InvalidArgument(detail: "not a sync position")),
                .success(page([entry(assetA, record: Data([1]))], next: Data([1]))),
            ])

            let drain = try await driver(verbs, store: MemoryStore(kept), sink: DrainSink()).sync()

            #expect(verbs.cursors == [Data([7]), Data()])
            #expect(drain.level == 1)
        }

        @Test("a page that claims more without advancing the cursor stops the drain")
        func stalledCursorStops() async {
            let verbs = ScriptedVerbs(pages: [.success(page([], next: Data(), more: true))])

            await #expect(throws: FeedDrainError.cursorStalled) {
                try await driver(verbs, sink: DrainSink()).sync()
            }
        }

        @Test("the state file round-trips and an absent file loads as none")
        func stateFileRoundTrips() throws {
            let file = FFISyncStateFile(url: stagingDirectory().appending(path: "state.json"))
            #expect(try file.load() == nil)
            let state = FFISyncState(position: Data([1, 2]), heads: [assetA: Data([3])])

            try file.save(state)

            #expect(try file.load() == state)
        }

        @Test("the blob root is the API origin's /v1 root")
        func blobRoot() {
            #expect(FFISessionSyncVerbs.blobBaseURL(apiBaseURL: "https://capsule.test:8443") == "https://capsule.test:8443/v1")
            #expect(FFISessionSyncVerbs.blobBaseURL(apiBaseURL: "https://capsule.test/") == "https://capsule.test/v1")
        }
    }
}
