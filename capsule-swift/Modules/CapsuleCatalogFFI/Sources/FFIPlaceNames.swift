import CapsuleFoundation
import Foundation
import os

/// The place-name log. No line carries a coordinate or a name.
private let placesLog = Logger(subsystem: CapsuleLog.subsystem, category: "places")

/// The lookup verb of `FfiPlaces`, and nothing else of it, so the adapter is
/// tested over a double; the generated object conforms as declared.
protocol FFIPlaceNaming: Sendable {
    func nameAt(latitude: Double, longitude: Double, languages: [String]) throws -> FfiPlaceName?
}

extension FfiPlaces: FFIPlaceNaming {}

/// Names coordinates with the Rust core's offline geocoder (`FfiPlaces.name_at`).
///
/// A lookup opens no connection (ADR-0046; Places, rule N6). It reads the
/// datasets in the directory given, or the ones built into the core, which name
/// countries and states.
public struct FFIPlaceNames: Sendable {
    private let places: any FFIPlaceNaming
    private let languages: @Sendable () -> [String]

    /// Name places from the datasets in `directory`, which need not exist yet.
    public init(directory: URL) {
        self.init(source: FfiPlaces(directory: directory.path(percentEncoded: false)))
    }

    /// Name places through `source`, in the languages `languages` gives at each
    /// lookup. The seam tests drive.
    init(
        source: any FFIPlaceNaming,
        languages: @escaping @Sendable () -> [String] = { Locale.preferredLanguages }
    ) {
        places = source
        self.languages = languages
    }

    /// The name of the place at a point, or `nil` when it has none or the
    /// lookup failed. Runs off the caller's actor: it reads files.
    public func name(latitude: Double, longitude: Double) async -> String? {
        do {
            return try places.nameAt(latitude: latitude, longitude: longitude, languages: languages())?.label
        } catch {
            placesLog.error("place name lookup failed: \(String(describing: error), privacy: .private)")
            return nil
        }
    }
}
