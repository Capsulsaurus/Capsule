import AssetKit
import Foundation

/// Turns a coordinate into the name of the place it is in.
///
/// A protocol so the source of names is substitutable. Names come only from the
/// offline geocoder in the core, which never opens a network connection for a
/// lookup (ADR-0046; Places, rules N6 and N7). Until that path exists every
/// screen uses ``NoPlaceNameResolver`` and shows the location without a name.
public protocol PlaceNameResolver: Sendable {
    /// The place name for a coordinate, or `nil` when it cannot be named.
    func placeName(for coordinate: AssetCoordinate) async -> String?
}

/// The resolver that names nothing.
///
/// The default everywhere: a viewer built without an explicit resolver shows the
/// location with no name, and asks nobody anything.
public struct NoPlaceNameResolver: PlaceNameResolver {
    public init() {}
    public func placeName(for _: AssetCoordinate) async -> String? { nil }
}
