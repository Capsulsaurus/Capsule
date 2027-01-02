//! The Capsule server: one Kynos REST/OpenAPI application.
//!
//! # Why this crate exists
//!
//! The previous server was Salvo, and its wire-contract types were themselves salvo-typed, so
//! replacing it was never a transport swap (`SLICES.md`, the salvo→kynos row). The
//! response taxonomy moved into a framework-free crate so the contract could outlive the transport;
//! that crate retired with the Salvo tree it adapted (ADR-0004), and this crate is where the
//! surfaces the taxonomy described get rebuilt. `problem`, `limits` and `body` own it now.
//!
//! # What the framework buys, and why it was chosen
//!
//! Kynos derives the description from the types the server runs on. There is no second
//! declaration of a status, a path parameter or a body shape, so there is nothing for the
//! description to drift from. That matters here specifically: the Salvo surface had **thirteen
//! response variants that rendered a status the published schema never declared** —
//! a `Writer` said `423`, its `EndpointOutRegister` never registered one, and the generated
//! client could not map it. That failure is not expressible in this crate, because the status
//! is part of the return type.
//!
//! # Structure
//!
//! One application composed from cohesive internal modules — not separate public transports or
//! microservices; each behaviour module is owned by its namesake design doc. Authentication
//! state and upload-session state stay behind separate Capsule-owned ports, each with a
//! Postgres adapter and a deterministic in-memory double; every durable port is on Postgres too
//! (ADR-0015). No generic CAS, transfer or TTL abstraction is planned.
//!
//! Each module owns one port and, where it has one, the surface over it. [`routes`](mod@routes) is the only
//! module that knows about HTTP: everything under it — [`activity`], [`album`], [`clock`], [`directory`], [`discovery`],
//! [`enrollment`], [`escrow`], [`federation`], [`gc`], [`health`], [`index`], [`membership`],
//! [`moderation`],
//! [`negotiation`], [`quota`],
//! [`scrub`], [`doctor`], [`jobs`], [`serve`],
//! [`share`], [`store`],
//! [`sync`], [`upload`],
//! [`verify`] — is framework-free and testable without a router, which is why the operator
//! workers ([`gc`], [`scrub`]) have no wire surface at all and cost nothing to exercise.
//!
//! # How a process is assembled
//!
//! [`config`] reads what an operator decided; [`boot`] turns it into the one [`App`] the router
//! is built with. Both are library modules rather than binary code, because a composition root
//! that lives in `main` is a composition root nothing tests: `boot::assemble` is driven by unit
//! tests here and by the binary identically, so "the server can be built at all" is an
//! assertion rather than something discovered on a deployment.
//!
//! # Every port has a double, and four of them have Postgres besides
//!
//! Every port in this crate has a deterministic in-memory adapter and a conformance suite, and
//! that ordering was deliberate rather than an omission: the contract and its suite are what a
//! real adapter is written *against*, and a port with two implementations before it has one
//! suite is a port whose two implementations will disagree.
//!
//! Every port now has its second implementation on Postgres (#402, #446; the expiring-state
//! ports since ADR-0015), each passing the same case list as its double — the two OIDC stores
//! included, so a durable boot that configures OIDC runs on them.
//!
//! **The suite still runs without a container.** Every Postgres case is gated on
//! `CAPSULE_TEST_POSTGRES=1` and prints one line naming itself when it is skipped, so
//! `cargo nextest run` on a machine with no container runtime is green and says what it did not
//! prove — which is the framework's acceptance gap.

pub mod activity;
pub mod album;
pub mod app;
pub mod attestation;
pub mod auth;
pub mod blob;
pub mod body;
pub mod boot;
pub mod cli;
pub mod client_addr;
pub mod clock;
pub mod compression;
pub mod config;
pub mod counter;
pub mod directory;
pub mod discovery;
pub mod doctor;
pub mod drop;
pub mod enrollment;
pub mod escrow;
pub mod federation;
pub mod gc;
pub mod hashing;
pub mod health;
pub mod index;
pub mod jobs;
pub mod ledger;
pub mod limits;
pub mod loss;
pub mod membership;
pub mod moderation;
pub mod negotiation;
mod openapi;
mod page_cache;
pub mod panics;
pub mod postgres;
pub mod problem;
pub mod quota;
pub mod request_span;
pub mod routes;
pub mod scrub;
pub mod serve;
pub mod share;
pub mod store;
pub mod sync;
pub mod upload;
pub mod verify;

use kynos::middleware::catch_panic::Propagate;
use kynos::middleware::stack::Cons;
use kynos::prelude::*;
use kynos::router::group::Group;
use kynos::router::service::Service;

pub use self::app::App;

/// Assembles the router.
///
/// One function, used by [`service`], by the OpenAPI emitter and by the conformance tests, so
/// all three describe the same server. A surface reachable in production but absent from the
/// tested router would be a surface nothing proves anything about.
///
/// It takes no context *value* — [`App`] appears only as a type parameter — which is what lets
/// [`openapi`](fn@openapi) describe the whole server without a database, a cache or a signing key. The
/// description is a property of the types, not of a running deployment.
pub fn router() -> Router<App, Propagate, ServerInterceptors, impl Sized> {
    Router::<App>::new()
        // **Outermost of all.** One span per request, with the request id this server mints,
        // around everything below — so every event the chain emits carries the id and, once the
        // bearer scheme admits the request, the session — and the id stamped on the final
        // problem body and on every response's `X-Request-Id`. See [`request_span`].
        .intercept(request_span::RequestSpan::new())
        // **Outermost of the rewriters.** Kynos runs a chain head-first, so this sees every problem the rest of
        // the chain produces — the body-size `413` below it, an extractor's `400`/`415`/`422`,
        // and the bearer scheme's `401`/`403` — and fills in the `error.*` code none of those
        // framework-owned types has a seam to carry. See [`problem`].
        .intercept(problem::CodedProblems::new())
        // Inside the coder and outside everything that can refuse: the protocol window rides
        // **every** response — the body-size `413` below, an extractor's `400`, the bearer
        // scheme's `401`, the gate's own `426` — because each of those is produced beneath this
        // and passes back up through it. See [`negotiation`].
        .intercept(negotiation::Negotiation::new())
        // Innermost of the router's own: a panic in a group's interceptor, an extractor or a
        // handler becomes a `500` here, and passes back up through the three above, which code
        // it, advertise the window on it and stamp its request id. See [`panics`].
        .intercept(panics::CatchPanics::new())
        // The body-size cap is **not** mounted here. It sits on every group below instead — each
        // group carrying the cap its own operations need — because Kynos refuses two `413`
        // producers on one route, so a router-wide cap would leave no group room for a tighter
        // one (#478). Every operation is still covered by exactly one, including the sixteen the
        // protocol gate exempts, whose groups hold the cap and, on the writes, [`problem::TooEarly`]
        // ahead of it, and no gate. The cap comes before the gate, so an oversized body is refused
        // before the gate reads anything. Three things sit ahead of the cap: the early-data
        // refusal and the federation gate, neither of which reads a body, and
        // [`upload::body::LengthlessChunkDeadline`] on the two chunk groups, which does read a
        // length-less body, under the chunk read pace, because the cap would otherwise read it
        // whole with no clock (#717). A body that declares its length is not read by the
        // deadline and meets the cap first. See [`limits`].
        // The protocol gate is two `Group`s, not a router interceptor, for two reasons the type
        // system makes concrete. First, the design exempts sixteen operations, and a group is how
        // Kynos spells "these and not those": an operation mounted inside declares the handshake
        // parameters and the gate's statuses, one in the cap-only group below does not and still
        // carries the response headers. Second, the design holds a **write** to the window (a
        // grammatical date outside it is `426`) and a **read** to the grammar only ("reads of any
        // past version succeed", threat-model/validation.md) — and since an interceptor's
        // declaration is its type, a read operation must sit behind a gate whose `Short` has no
        // `426` in it, or the document would promise a status the read never renders. So the
        // non-safe operations sit behind `ProtocolGate` and the `GET`/`HEAD` ones behind
        // `ProtocolReadGate`. `tests/conformance.rs` pins both sets and the exempt sixteen against
        // the emitted document and walks every operation on the wire, so a route cannot change
        // gate by accident.
        //
        // Several `mount` calls per group, not one. Kynos's `EndpointSet` is implemented for
        // tuples up to sixteen and the seventeenth operation is a compile error, so a split is
        // forced — but grouping by surface rather than cutting at the arbitrary boundary is what
        // makes the next addition obvious rather than a puzzle.
        //
        // The gated writes are two groups split by **cap**, not by surface (#576): everything
        // whose largest legitimate body is bounded carries [`limits::bounded_body_size`], and only
        // the chunk-carrying and protocol-unbounded writes, in the group after it, keep the
        // backstop.
        //
        // Every group of non-safe operations — gated or exempt — opens with
        // [`problem::TooEarly`], ahead of its body cap, so a write forwarded as TLS early data is
        // `425` before a byte of its body is read (design/networking.md, HTTP Transport). A group
        // of reads carries none, for the gates' reason: an interceptor's declaration is its type,
        // and a read never renders the `425`. That is also why the exempt group is split into its
        // reads and its two session-upkeep writes.
        .group(
            Group::<App>::new("/")
                .intercept(problem::TooEarly::new())
                .intercept(limits::bounded_body_size())
                .intercept(negotiation::ProtocolGate::new())
                // The account: opening sessions and revoking them all. Refreshing and closing one
                // are exempt, in the cap-only group at the end.
                .mount(kynos::routes![
                    routes::auth::register_user,
                    routes::auth::login_user,
                    routes::auth::revoke_all_challenge,
                    routes::auth::revoke_all,
                    routes::auth::reauthenticate,
                    routes::devices::revoke_session,
                    routes::directory::publish_device_directory,
                    routes::directory::revoke_account,
                    routes::escrow::store_escrow,
                    routes::escrow::store_album_keys,
                ])
                // What an account changes about itself, its second factor, and the other way
                // a session is opened: through an external identity provider.
                .mount(kynos::routes![
                    routes::account_id::change_account_id,
                    routes::profile::update_profile,
                    routes::profile::change_password,
                    routes::totp::totp_enroll,
                    routes::totp::totp_verify_enrollment,
                    routes::totp::totp_disable,
                    routes::totp::totp_verify_login,
                    routes::oidc::begin_oidc_login,
                    routes::oidc::begin_oidc_reauthentication,
                    routes::oidc::complete_oidc_login,
                    routes::oidc::begin_oidc_device_login,
                    routes::oidc::poll_oidc_device_login,
                ])
                // The cross-device add: one code, one channel, and the writes into it.
                .mount(kynos::routes![
                    routes::enroll::issue_enrollment_code,
                    routes::enroll::redeem_enrollment_code,
                    routes::enroll::relay_enrollment_payload,
                    routes::enroll::close_enrollment_channel,
                ])
                // The library's own bounded writes: albums, upgrades, rosters, verification.
                .mount(kynos::routes![
                    routes::albums::provision_album,
                    routes::albums::set_default_album,
                    routes::upgrade::begin_album_upgrade,
                    routes::upgrade::abort_album_upgrade,
                    routes::roster::publish_album_roster,
                    routes::moderation::block_account,
                    routes::moderation::unblock_account,
                    routes::upload::cancel_upload,
                    routes::hand_off::register_hand_off,
                    routes::hand_off::start_hand_off,
                    routes::hand_off::withdraw_hand_off,
                    routes::storage::verify_storage,
                    routes::reannounce::reannounce_manifests,
                ])
                // Share links and guest drops: the owner's bounded writes on both.
                .mount(kynos::routes![
                    routes::share::revoke_share,
                    routes::drop::provision_link,
                    routes::drop::revoke_link,
                    routes::drop::adopt_drop,
                    routes::drop::discard_drop,
                ]),
        )
        // The gated writes that keep the backstop, apart from the chunk route (the group after
        // this one). `create_upload`, so the upload route answers a breach of the protocol's
        // chunk bound itself with `413 error.upload.chunk_too_large`; `apply_op`, whose
        // `metadata-update` carries the encrypted sidecar inline and nothing bounds a sidecar's
        // size; and `issue_share`, whose `serves` enumerates every blob a whole-album link may
        // serve. See [`limits::body_size`].
        .group(
            Group::<App>::new("/")
                .intercept(problem::TooEarly::new())
                .intercept(limits::body_size())
                .intercept(negotiation::ProtocolGate::new())
                .mount(kynos::routes![
                    routes::upload::create_upload,
                    routes::ops::apply_op,
                    routes::share::issue_share,
                ]),
        )
        // The album chunk route, alone so the length-less chunk deadline covers it and nothing
        // else (#717). Mounted **outside** the body-size cap, which would otherwise read a
        // length-less body whole with no clock before the chunk extractor's deadline could start.
        // See [`upload::body`].
        .group(
            Group::<App>::new("/")
                .intercept(problem::TooEarly::new())
                .intercept(upload::body::LengthlessChunkDeadline::new())
                .intercept(limits::body_size())
                .intercept(negotiation::ProtocolGate::new())
                .mount(kynos::routes![routes::upload::append_chunk]),
        )
        // Federation's lifecycle: minting, revoking and refreshing the capability a peer pulls
        // with, the signed report intake, and the receiving half — a member's subscriptions to
        // albums other servers host (#1035). The pull itself is `sync_feed` and `get_blob` in
        // the read group below — federation adds no new data protocol (design/federation/index.md).
        //
        // Its own group rather than a fifth `mount` on the one above, for two reasons: these
        // are one surface and the sixteen-operation tuple ceiling is close, and they carry a
        // **tighter body cap** than the rest of the writes — no body here is anywhere near an
        // upload chunk, and `submit_federated_report` and `submit_pull_hint` are the server's only
        // writes whose caller holds no credential of this server's.
        // See [`crate::limits::MAX_FEDERATION_BODY_BYTES`].
        //
        // The `FEDERATION_ENABLED` gate is the group's **first** interceptor, so a deployment that
        // does not federate answers `404` before the body cap, the handshake or the operation's
        // credential is looked at (#509). See [`routes::federation::FederationGate`].
        .group(
            Group::<App>::new("/")
                .intercept(routes::federation::FederationGate::new())
                .intercept(problem::TooEarly::new())
                .intercept(limits::federation_body_size())
                .intercept(negotiation::ProtocolGate::new())
                .mount(kynos::routes![
                    routes::federation::issue_capability,
                    routes::federation::revoke_capability,
                    routes::federation::refresh_capability,
                    routes::federation::submit_federated_report,
                    routes::hints::submit_pull_hint,
                    routes::subscriptions::subscribe_album,
                    routes::subscriptions::unsubscribe_album,
                ]),
        )
        // The federation reads: a member's own subscriptions (#1035), and what was pulled for
        // them (#1160). Behind the same gate, first, so a deployment that does not federate
        // answers them `404` like every other federation operation; held to the read
        // handshake, as every `GET` is.
        .group(
            Group::<App>::new("/")
                .intercept(routes::federation::FederationGate::new())
                .intercept(limits::bounded_body_size())
                .intercept(negotiation::ProtocolReadGate::new())
                .mount(kynos::routes![
                    routes::subscriptions::list_subscriptions,
                    routes::subscriptions::get_pulled_asset_metadata,
                ]),
        )
        // The one federation read that is compressed, in a group of its own because an
        // interceptor covers its whole group. See [`compression`].
        .group(
            Group::<App>::new("/")
                .intercept(routes::federation::FederationGate::new())
                .intercept(limits::bounded_body_size())
                .intercept(negotiation::ProtocolReadGate::new())
                .intercept(compression::lists())
                .mount(kynos::routes![routes::subscriptions::list_pulled_assets]),
        )
        // The reads: every gated `GET` and `HEAD`. Held to the handshake's grammar, admitted at
        // any protocol date, and declaring the `400` alone. None takes a body, so the bounded cap.
        .group(
            Group::<App>::new("/")
                .intercept(limits::bounded_body_size())
                .intercept(negotiation::ProtocolReadGate::new())
                .mount(kynos::routes![
                    routes::directory::fetch_device_directory,
                    routes::escrow::fetch_escrow,
                    routes::escrow::escrow_status,
                    routes::profile::get_profile,
                    routes::enroll::drain_enrollment_channel,
                    routes::upgrade::album_upgrade_phase,
                    routes::quota::get_quota,
                    routes::moderation::moderation_record,
                    routes::albums::get_default_album,
                    routes::upload::head_upload,
                    routes::receipts::get_upload_receipt,
                    routes::blob::get_blob,
                    routes::drop::list_inbox,
                    routes::drop::get_drop_content,
                    routes::drop::list_upload_links,
                ])
                // The reads past the tuple ceiling of the mount above: the recovery surface's
                // third, the account's album key escrows (#741), the account activity log, the chunk
                // hashes of a file, and the account's share links.
                .mount(kynos::routes![
                    routes::escrow::list_album_keys,
                    routes::activity::list_activity,
                    routes::blob::get_blob_chunk_hashes,
                    routes::hand_off::read_hand_off,
                    routes::moderation::list_blocks,
                    routes::share::list_shares,
                ]),
        )
        // The gated reads whose answers are compressed: the lists and the feed on the allowlist,
        // and nothing else. Moving an operation in here is a decision about what its compressed
        // length reveals. See [`compression`].
        .group(
            Group::<App>::new("/")
                .intercept(limits::bounded_body_size())
                .intercept(negotiation::ProtocolReadGate::new())
                .intercept(compression::lists())
                .mount(kynos::routes![
                    routes::devices::list_devices,
                    routes::sessions::list_upload_sessions,
                    routes::sync::sync_feed,
                    routes::assets::get_asset_receipts,
                ]),
        )
        // **The sixteen operations the design exempts from the gate**, in a group of their
        // own so neither gated group above covers them (`api-surfaces.md`, "Negotiation Across
        // Transports"). `GET /v1/version` is the reachability probe a client hits before it
        // knows the window. The five `/.well-known/capsule/*` records are public discovery,
        // read before any handshake. The three `/s/{opaque_id}*` share reads must answer an
        // indistinguishable `404` (share-links.md), which a `426` would turn into a probing
        // oracle. The three `/d/{opaque_id}*` guest operations — the two deposits and the drop's
        // status probe — have their protocol pinned at link issuance (web-upload.md), so a
        // browser guest has nothing to assert. Refreshing and
        // closing a session (`POST /v1/auth/refresh`, `POST /v1/auth/logout`) are session
        // upkeep, not library writes: reads are admitted at any protocol date, so a `426` on the
        // refresh that keeps the read's access token alive would sign an out-of-window client
        // out of the reads it is still allowed, and a `426` on logout would leave open a session
        // its holder asked to close (#527). Opening one (`login`, `register`) stays gated. All
        // sixteen still carry the response headers, because `Negotiation` is the router's.
        //
        // No negotiation gate: the cap is per-group, and these sixteen are still covered by one
        // each. The nine reads, the drop's status probe among them, take the bounded cap alone. The
        // two session-upkeep writes (refresh, logout) and the two drop deposits also carry
        // [`problem::TooEarly`], since a write must not be replayed from TLS early data. The two
        // drop deposits keep the backstop cap, because a guest's drop chunk
        // is as large as an upload chunk, and sit in two groups: `create_drop` alone, and
        // `append_drop_chunk` alone with the length-less chunk deadline (#717), as the album
        // chunk route is above.
        .group(
            Group::<App>::new("/")
                .intercept(limits::bounded_body_size())
                .mount(kynos::routes![
                    routes::health::livez,
                    routes::health::readyz,
                    routes::version::get_version,
                    routes::well_known::attestation_keys,
                    routes::well_known::server_info,
                    routes::well_known::deprecation_announcements,
                    routes::well_known::revoked_jti,
                    routes::well_known::account_revocation,
                    routes::share::share_metadata,
                    routes::share::share_wrapped_secret,
                    routes::share::share_blob,
                    routes::drop::drop_status,
                ]),
        )
        // The exempt session-upkeep writes, apart from the exempt reads only so that they, and
        // not the reads, refuse early data.
        .group(
            Group::<App>::new("/")
                .intercept(problem::TooEarly::new())
                .intercept(limits::bounded_body_size())
                .mount(kynos::routes![
                    routes::auth::refresh_token,
                    routes::auth::logout,
                ]),
        )
        .group(
            Group::<App>::new("/")
                .intercept(problem::TooEarly::new())
                .intercept(limits::body_size())
                .mount(kynos::routes![routes::drop::create_drop]),
        )
        // The guest's chunk route, alone for the album chunk route's reason (#717).
        .group(
            Group::<App>::new("/")
                .intercept(problem::TooEarly::new())
                .intercept(upload::body::LengthlessChunkDeadline::new())
                .intercept(limits::body_size())
                .mount(kynos::routes![routes::drop::append_drop_chunk]),
        )
}

/// The router's own interceptor stack, as [`router`]'s type names it.
///
/// Spelled out because a Kynos interceptor is part of the router's *type* — that is what makes
/// two interceptors answering with one status a compile error rather than a runtime surprise —
/// so mounting one changes this signature. That is a feature: the alias is the one place the
/// server's router-wide middleware stack is written down, and since these are the root router's
/// own interceptors, the stack Kynos also runs around every fallback (an unrouted `404`, a
/// `405`). The body-size cap is not in it: each group carries its own (see [`router`] and
/// [`limits`]), and the groups' stacks are the opaque last parameter of [`router`]'s type.
pub type ServerInterceptors = Cons<
    panics::CatchPanics,
    Cons<
        negotiation::Negotiation,
        Cons<problem::CodedProblems, Cons<request_span::RequestSpan, ()>>,
    >,
>;

/// Builds the service the server and the in-process tests both drive.
///
/// Kynos's `TestClient` drives a built `Service` directly — no socket, no port, no runtime
/// flavour — which is why the test suite needs no container for anything above the storage
/// ports. That is the framework's "test harnesses without live infrastructure" acceptance
/// gap.
///
/// # Errors
///
/// Returns an error if the router cannot be built — a route whose declared parameters do not
/// match its path template, two operations claiming the same method and path, or a guarded
/// operation whose context cannot authenticate the scheme guarding it.
pub fn service(context: App) -> kynos::Result<Service<App>> {
    service_behind(context, &client_addr::ProxyTrust::default())
}

/// Builds the service with the deployment's trusted-proxy policy (issue #704).
///
/// [`service`] is this with a policy that trusts nobody, which is what every in-process test
/// wants: the socket peer is the client and no forwarding header is read. `serve` passes the
/// policy [`config`] read, so the per-source limiters see the client behind the deployment's
/// proxies — and only behind the proxies it named.
///
/// # Errors
///
/// As [`service`].
pub fn service_behind(
    context: App,
    trust: &client_addr::ProxyTrust,
) -> kynos::Result<Service<App>> {
    router().trusted_proxies(trust.policy()).build(context)
}

/// The specification version Capsule's document targets.
///
/// **3.2, pinned deliberately.** `Router::openapi()` would emit the *lowest* version that
/// expresses the API without loss — a good default, and not what a committed contract wants.
/// `capsule-server/openapi.json` is checked in and generated from by spargen, so its version must
/// be a decision rather than a consequence: left to follow the API it would flip 3.1 → 3.2 the
/// day the first streamed response lands, churning the schema gate and regenerating the client
/// for a change nobody asked for. Kynos names this exact case — "reach for this when a
/// consumer's toolchain pins a version" — and `openapi_as` targets rather than downgrades, so a
/// construct 3.2 cannot express is an error listing what blocks it, never a document with
/// operations quietly missing.
const SPEC_VERSION: kynos::openapi::SpecVersion = kynos::openapi::SpecVersion::V3_2;

/// Emits the OpenAPI document for the assembled router.
///
/// This is the only path from the code to a description: there is no document to hand-edit and
/// therefore none to forget. `capsule-sdk` consumes the committed result, so it is a contract,
/// not a report.
///
/// # Errors
///
/// Returns an error if the router's types cannot be described, or if the API uses a construct
/// `SPEC_VERSION` cannot express.
pub fn openapi() -> kynos::Result<kynos::openapi::Document> {
    let mut document = router().openapi_as(SPEC_VERSION)?;
    // Kynos attaches `#[problem(extension)]` members at run time and describes none of
    // them, so every problem response would otherwise point at one generic `Problem` with
    // `additionalProperties: true` — and a generated client would lose the `code` the i18n
    // contract tells it to localize. See [`openapi`](crate::openapi) the module.
    openapi::describe_problem_extensions(&mut document);
    // Kynos describes a raw-byte body as the empty schema, which is true and useless to
    // a generator. Filled in with the binary marker so the SDK's client can be generated from
    // the whole document instead of most of it.
    openapi::describe_raw_byte_payloads(&mut document);
    // Issue #404: Kynos describes an interceptor's response headers on success responses only,
    // while [`negotiation::Negotiation`] attaches them to every response it forwards — errors
    // included. The walk files the same three declarations under every other response, so the
    // document promises exactly what the wire carries.
    openapi::describe_negotiation_headers(&mut document);
    // The same gap for [`request_span::RequestSpan`]'s `X-Request-Id`, which rides every
    // response the router sends, problems and fallbacks included.
    openapi::describe_request_id_header(&mut document);
    // What every operation shares — negotiation, the bearer scheme, the error contract — as the
    // document's description, from `openapi/contract.md`.
    openapi::describe_contract(&mut document);
    Ok(document)
}
