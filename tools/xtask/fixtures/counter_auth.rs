//! Classification tables extracted from the example router's auth test.
//! Kept independently so generator tests preserve hand-written comments even in a
//! product with no example backend. This is parser input, not a compiled test module.

/// Every method this service registers that answers an anonymous caller.
///
/// Not documentation. `every_registered_method_is_classified` fails when a method appears in
/// neither list, and the two loops below fail when a method does not behave as classified —
/// which is what makes forgetting to think about auth a test failure rather than a silently
/// public endpoint. They live in a test rather than beside the handlers because the assertion
/// is about the *router*, and only the router knows the whole set.
///
/// Names arrive in these lists two ways. `cargo xtask new-feature` registers four methods per
/// feature slice and writes all four into `PROTECTED` in the same run, so a name you did not
/// type is a method a generator mounted — and the handler beside it calls `ctx.principal()?`,
/// which is the only reason a list and a handler can be trusted to say the same thing.
const PUBLIC: &[&str] = &[
    "counter.v1.CounterService/Get",
    "counter.v1.CounterService/Increment",
    "counter.v1.CounterService/Decrement",
    "counter.v1.CounterService/Reset",
    "health.v1.HealthService/Live",
    "health.v1.HealthService/Ready",
];

/// Every method that requires an identity.
///
/// `Whoami` is the example's, and it exists to be here: see the comment on the RPC in
/// `proto/counter/v1/counter.proto`. Replacing it means moving these three tests onto the
/// replacement in the same commit, not deleting them.
const PROTECTED: &[&str] = &["counter.v1.CounterService/Whoami"];

/// Every method served without a credential that **no service registers** — reflection, and
/// so far only reflection.
///
/// A third list rather than entries in `PUBLIC`, because the `assert_eq!` below is an
/// *equality* against the routing table: `build_router` installs reflection around
/// `register_services`, so these names never reach that set, and loosening the equality to
/// admit them would delete the half that catches a classified method nobody registers.
///
/// Held to the same standard two ways instead: the equality's neighbouring assert refuses a
/// registered method here, and
/// `the_unauthenticated_non_service_methods_are_the_ones_the_router_mounts` pins this list to
/// what the router mounts. Unauthenticated *when served* — whether it is served is
/// configuration (`tests/api/reflection.rs`, `docs/adr/0019`).
const UNAUTHENTICATED_NON_SERVICE: &[&str] = &[
    "grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
    "grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo",
];
