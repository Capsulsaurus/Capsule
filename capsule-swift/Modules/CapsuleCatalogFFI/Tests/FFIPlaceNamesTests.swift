@testable import CapsuleCatalogFFI
import Foundation
import Testing

/// Answers every lookup the same way and records what it was asked.
private final class PlacesDouble: FFIPlaceNaming, @unchecked Sendable {
    private let lock = NSLock()
    private var asked: [[String]] = []
    private let answer: Result<FfiPlaceName?, any Error>

    init(_ answer: Result<FfiPlaceName?, any Error>) {
        self.answer = answer
    }

    var languagesAsked: [[String]] { lock.withLock { asked } }

    func nameAt(latitude _: Double, longitude _: Double, languages: [String]) throws -> FfiPlaceName? {
        lock.withLock { asked.append(languages) }
        return try answer.get()
    }
}

@Suite("Place names over the FFI")
struct FFIPlaceNamesTests {
    @Test("a place is shown by its label, in the languages of that moment")
    func labelIsShown() async {
        let name = FfiPlaceName(label: "Toronto, Ontario, Canada", country: "Canada", admin1: "Ontario", city: "Toronto")
        let double = PlacesDouble(.success(name))
        let names = FFIPlaceNames(source: double, languages: { ["fr-CA", "en"] })
        #expect(await names.name(latitude: 43.6, longitude: -79.4) == "Toronto, Ontario, Canada")
        #expect(double.languagesAsked == [["fr-CA", "en"]])
    }

    @Test("no name and a failed lookup both show nothing")
    func nothingIsShown() async {
        let failure = FfiPlacesError.Failed(failure: .storage, detail: "unreadable")
        for answer in [Result<FfiPlaceName?, any Error>.success(nil), .failure(failure)] {
            let names = FFIPlaceNames(source: PlacesDouble(answer), languages: { ["en"] })
            #expect(await names.name(latitude: 0, longitude: 0) == nil)
        }
    }

    /// Over the linked core and the dataset built into it.
    @Test("the core names a country and state before anything is fetched")
    func builtInDataset() async {
        let directory = URL.temporaryDirectory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        let names = FFIPlaceNames(
            source: FfiPlaces(directory: directory.path(percentEncoded: false)),
            languages: { ["en-CA"] }
        )
        #expect(await names.name(latitude: 43.6426, longitude: -79.3871) == "Ontario, Canada")
        #expect(await names.name(latitude: 30, longitude: -150) == nil)
    }
}
