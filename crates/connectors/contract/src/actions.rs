//! The closed lists of the contract: what a token may allow, on what, and what each route of the
//! `http` connector asks for.
//!
//! The same lists are in the policies, which decide, and in the OpenAPI documents, which the
//! clients read. `tests/routes.rs` fails when the three differ.

use std::fmt;

/// A name that is on none of the lists of the contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown {0}")]
pub struct Unknown(pub &'static str);

/// An enumeration whose variants have one name, the same in a token, in a policy and in JSON.
macro_rules! names {
    ($(#[$meta:meta])* $name:ident, $what:literal { $($(#[$doc:meta])* $variant:ident = $text:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name { $($(#[$doc])* $variant,)+ }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant,)+];

            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text,)+ }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = $crate::actions::Unknown;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                match text {
                    $($text => Ok(Self::$variant),)+
                    _ => Err($crate::actions::Unknown($what)),
                }
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                text.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

pub(crate) use names;

names! {
    /// Who receives a request. The name is the first half of an audience: `http:lb-03`.
    Service, "service" {
        /// The connector of one instance of Sōzu.
        Http = "http",
        /// The connector of one cluster of load balancers.
        Admin = "admin",
        /// What signs the tokens, for the admin only.
        Issuer = "issuer",
    }
}

names! {
    /// What a right allows.
    Action, "action" {
        InstanceRead = "instance:read",
        ConfigRead = "config:read",
        CertificateRead = "certificate:read",
        MetricsRead = "metrics:read",
        EventRead = "event:read",
        OperationRead = "operation:read",
        ConfigApply = "config:apply",
        ConfigDelete = "config:delete",
        CertificateApply = "certificate:apply",
        RevocationPublish = "revocation:publish",
        LifecycleManage = "lifecycle:manage",
        StateExport = "state:export",
        StateImport = "state:import",
        ConfigReload = "config:reload",
        SessionClose = "session:close",
        MemberRead = "member:read",
        MemberEnroll = "member:enroll",
        DesiredRead = "desired:read",
        DesiredWrite = "desired:write",
        ReconciliationRead = "reconciliation:read",
        ReconciliationStart = "reconciliation:start",
        ReconciliationCancel = "reconciliation:cancel",
        ObservationPublish = "observation:publish",
        MandateGrant = "mandate:grant",
        MandateRevoke = "mandate:revoke",
        AuditRead = "audit:read",
    }
}

names! {
    /// What a right is on.
    ResourceType, "type of resource" {
        Instance = "instance",
        Listener = "listener",
        Frontend = "frontend",
        /// The `cluster_id` of Sōzu. A cluster of load balancers is no resource.
        BackendCluster = "backend-cluster",
        Backend = "backend",
        Certificate = "certificate",
        Limit = "limit",
        RevocationList = "revocation-list",
        Member = "member",
        DesiredRevision = "desired-revision",
        Reconciliation = "reconciliation",
        Observation = "observation",
        Mandate = "mandate",
        Audit = "audit",
    }
}

names! {
    Method, "method" {
        Get = "GET",
        Put = "PUT",
        Post = "POST",
        Patch = "PATCH",
        Delete = "DELETE",
    }
}

impl Service {
    /// The actions that this service knows. It refuses any other one, even with the right.
    pub const fn actions(self) -> &'static [Action] {
        use Action::*;
        match self {
            Self::Http => &[
                InstanceRead,
                ConfigRead,
                CertificateRead,
                MetricsRead,
                EventRead,
                OperationRead,
                ConfigApply,
                ConfigDelete,
                CertificateApply,
                RevocationPublish,
                LifecycleManage,
                StateExport,
                StateImport,
                ConfigReload,
                SessionClose,
            ],
            Self::Admin => &[
                MemberRead,
                MemberEnroll,
                DesiredRead,
                DesiredWrite,
                ReconciliationRead,
                ReconciliationStart,
                ReconciliationCancel,
                ObservationPublish,
                MandateGrant,
                MandateRevoke,
                AuditRead,
                ConfigRead,
                CertificateRead,
            ],
            Self::Issuer => &[MandateGrant, MandateRevoke, MemberEnroll],
        }
    }
}

impl Action {
    /// A read still passes with a stale revocation list, and without a proof of possession.
    pub const fn is_read(self) -> bool {
        use Action::*;
        matches!(
            self,
            InstanceRead
                | ConfigRead
                | CertificateRead
                | MetricsRead
                | EventRead
                | OperationRead
                | MemberRead
                | DesiredRead
                | ReconciliationRead
                | AuditRead
        )
    }

    /// The configuration of the connector has to open such an action by its name.
    pub const fn is_privileged(self) -> bool {
        use Action::*;
        matches!(
            self,
            LifecycleManage | StateExport | StateImport | ConfigReload | SessionClose
        )
    }
}

/// Where a route finds the identifier that an attenuation looks at.
///
/// Its [`Display`](fmt::Display) is the expression of `x-biscuit` in `openapi/http.yaml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// `*`: a collection, without one identifier.
    Collection,
    /// The name of the instance, from the configuration of the connector.
    Member,
    /// [`listener_id`](crate::canonical::listener_id) of the body.
    ComputedListenerId,
    /// [`frontend_id`](crate::canonical::frontend_id) of the body.
    ComputedFrontendId,
    Path(&'static str),
    Query(&'static str),
    /// A parameter of the query without which the request is refused, before any decision.
    RequiredQuery(&'static str),
    Body(&'static str),
    /// `first/second`.
    Pair(&'static Source, &'static Source),
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Collection => f.write_str("*"),
            Self::Member => f.write_str("$connector.member"),
            Self::ComputedListenerId => f.write_str("$computed.listener_id"),
            Self::ComputedFrontendId => f.write_str("$computed.frontend_id"),
            Self::Path(name) => write!(f, "$request.path.{name}"),
            Self::Query(name) | Self::RequiredQuery(name) => write!(f, "$request.query.{name}"),
            Self::Body(name) => write!(f, "$request.body#/{name}"),
            Self::Pair(first, second) => write!(f, "{{{first}}}/{{{second}}}"),
        }
    }
}

/// What a refusal of one right does to the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnRefusal {
    /// The request is refused.
    Deny,
    /// The answer leaves the content out, and says so.
    Gap,
}

/// One question that a route asks of the token:
/// [`Verified::authorize`](crate::biscuit::Verified::authorize) is called once for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Right {
    pub action: Action,
    /// The target, which the attenuations look at.
    pub resource: (ResourceType, Source),
    /// The types on which the right is due, every one.
    pub affects: &'static [ResourceType],
    /// The backend clusters that the request names, every one.
    ///
    /// - An absent field of the body, and an empty value, declare the empty string.
    /// - An absent [`Source::Query`] declares nothing, and a repeated one declares each value.
    /// - An absent [`Source::RequiredQuery`] is a 400. Left out of the declaration instead, it would
    ///   let a token that is kept to some clusters take an object from another one.
    pub backend_clusters: &'static [Source],
    pub on_refusal: OnRefusal,
}

/// A route of the `http` connector and the rights that it asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub method: Method,
    /// The template of the path, as in `openapi/http.yaml`.
    pub path: &'static str,
    pub rights: &'static [Right],
}

const fn right(
    action: Action,
    on: ResourceType,
    id: Source,
    affects: &'static [ResourceType],
    backend_clusters: &'static [Source],
) -> Right {
    Right {
        action,
        resource: (on, id),
        affects,
        backend_clusters,
        on_refusal: OnRefusal::Deny,
    }
}

const fn route(method: Method, path: &'static str, rights: &'static [Right]) -> Route {
    Route {
        method,
        path,
        rights,
    }
}

/// Every route of the `http` connector that needs a token. `/livez` and `/readyz` need none.
///
/// It is the table `x-biscuit` of `openapi/http.yaml`.
#[rustfmt::skip]
pub static HTTP_ROUTES: &[Route] = {
    use Action::*;
    use Method::*;
    use ResourceType::*;
    use Source::{Body, Collection, ComputedFrontendId, ComputedListenerId, Member as ThisMember, Pair, Path, Query, RequiredQuery};

    const LISTENER: Source = Path("listener_id");
    const FRONTEND: Source = Path("frontend_id");
    const CLUSTER: Source = Path("backend_cluster_id");
    const BACKEND: Source = Path("backend_key");
    const CERTIFICATE: Source = Pair(&LISTENER, &Path("fingerprint"));
    const NEW_CERTIFICATE: Source = Pair(&LISTENER, &Body("expected_fingerprint"));
    // The ones a frontend leaves and joins: each counts as much as the other.
    const CURRENT: Source = RequiredQuery("current_backend_cluster_id");
    const NEW: Source = Body("backend_cluster_id");

    &[
        route(Get, "/v1/instance", &[right(InstanceRead, Instance, ThisMember, &[Instance], &[])]),
        route(Get, "/v1/instance/workers", &[right(InstanceRead, Instance, ThisMember, &[Instance], &[])]),
        route(Get, "/v1/instance/capabilities", &[right(InstanceRead, Instance, ThisMember, &[Instance], &[])]),
        route(Get, "/v1/state", &[
            right(ConfigRead, Instance, ThisMember, &[Listener, Frontend, BackendCluster, Backend, Limit], &[]),
            Right { on_refusal: OnRefusal::Gap, ..right(CertificateRead, Instance, ThisMember, &[Certificate], &[]) },
        ]),
        route(Get, "/v1/listeners", &[right(ConfigRead, Listener, Collection, &[Listener], &[])]),
        route(Post, "/v1/listeners", &[right(ConfigApply, Listener, ComputedListenerId, &[Listener], &[])]),
        route(Get, "/v1/listeners/{listener_id}", &[right(ConfigRead, Listener, LISTENER, &[Listener], &[])]),
        route(Patch, "/v1/listeners/{listener_id}", &[right(ConfigApply, Listener, LISTENER, &[Listener], &[])]),
        route(Delete, "/v1/listeners/{listener_id}", &[right(ConfigDelete, Listener, LISTENER, &[Listener], &[])]),
        route(Put, "/v1/listeners/{listener_id}/activation", &[right(ConfigApply, Listener, LISTENER, &[Listener], &[])]),
        route(Delete, "/v1/listeners/{listener_id}/activation", &[right(ConfigDelete, Listener, LISTENER, &[Listener], &[])]),
        route(Get, "/v1/listeners/{listener_id}/certificates", &[right(CertificateRead, Certificate, Collection, &[Certificate], &[])]),
        route(Post, "/v1/listeners/{listener_id}/certificates", &[right(CertificateApply, Certificate, NEW_CERTIFICATE, &[Certificate], &[])]),
        route(Get, "/v1/listeners/{listener_id}/certificates/{fingerprint}", &[right(CertificateRead, Certificate, CERTIFICATE, &[Certificate], &[])]),
        route(Put, "/v1/listeners/{listener_id}/certificates/{fingerprint}", &[right(CertificateApply, Certificate, CERTIFICATE, &[Certificate], &[])]),
        route(Delete, "/v1/listeners/{listener_id}/certificates/{fingerprint}", &[right(ConfigDelete, Certificate, CERTIFICATE, &[Certificate], &[])]),
        route(Get, "/v1/certificates", &[right(CertificateRead, Certificate, Collection, &[Certificate], &[])]),
        route(Get, "/v1/frontends", &[right(ConfigRead, Frontend, Collection, &[Frontend], &[Query("backend_cluster_id")])]),
        route(Post, "/v1/frontends", &[right(ConfigApply, Frontend, ComputedFrontendId, &[Frontend], &[NEW])]),
        route(Get, "/v1/frontends/{frontend_id}", &[right(ConfigRead, Frontend, FRONTEND, &[Frontend], &[])]),
        route(Put, "/v1/frontends/{frontend_id}", &[right(ConfigApply, Frontend, FRONTEND, &[Frontend], &[CURRENT, NEW])]),
        route(Delete, "/v1/frontends/{frontend_id}", &[right(ConfigDelete, Frontend, FRONTEND, &[Frontend], &[CURRENT])]),
        route(Get, "/v1/backend-clusters", &[right(ConfigRead, BackendCluster, Collection, &[BackendCluster], &[])]),
        route(Get, "/v1/backend-clusters/{backend_cluster_id}", &[right(ConfigRead, BackendCluster, CLUSTER, &[BackendCluster], &[CLUSTER])]),
        route(Put, "/v1/backend-clusters/{backend_cluster_id}", &[right(ConfigApply, BackendCluster, CLUSTER, &[BackendCluster], &[CLUSTER])]),
        route(Delete, "/v1/backend-clusters/{backend_cluster_id}", &[right(ConfigDelete, BackendCluster, CLUSTER, &[BackendCluster, Frontend, Backend], &[CLUSTER])]),
        route(Get, "/v1/backend-clusters/{backend_cluster_id}/deletion-effects", &[right(ConfigRead, BackendCluster, CLUSTER, &[BackendCluster, Frontend, Backend], &[CLUSTER])]),
        route(Put, "/v1/backend-clusters/{backend_cluster_id}/health-check", &[right(ConfigApply, BackendCluster, CLUSTER, &[BackendCluster], &[CLUSTER])]),
        route(Delete, "/v1/backend-clusters/{backend_cluster_id}/health-check", &[right(ConfigDelete, BackendCluster, CLUSTER, &[BackendCluster], &[CLUSTER])]),
        route(Get, "/v1/backend-clusters/{backend_cluster_id}/backends", &[right(ConfigRead, Backend, Collection, &[Backend], &[CLUSTER])]),
        route(Get, "/v1/backend-clusters/{backend_cluster_id}/backends/{backend_key}", &[right(ConfigRead, Backend, BACKEND, &[Backend], &[CLUSTER])]),
        route(Put, "/v1/backend-clusters/{backend_cluster_id}/backends/{backend_key}", &[right(ConfigApply, Backend, BACKEND, &[Backend], &[CLUSTER])]),
        route(Delete, "/v1/backend-clusters/{backend_cluster_id}/backends/{backend_key}", &[right(ConfigDelete, Backend, BACKEND, &[Backend], &[CLUSTER])]),
        route(Get, "/v1/limits", &[right(ConfigRead, Limit, Collection, &[Limit], &[])]),
        route(Put, "/v1/limits/{limit_name}", &[right(ConfigApply, Limit, Path("limit_name"), &[Limit], &[])]),
        route(Get, "/v1/metrics", &[right(MetricsRead, Instance, ThisMember, &[Instance], &[Query("backend_cluster_id")])]),
        route(Get, "/v1/events", &[right(EventRead, Instance, ThisMember, &[Instance], &[])]),
        route(Get, "/v1/operations", &[right(OperationRead, Instance, ThisMember, &[Instance], &[])]),
        route(Get, "/v1/operations/{operation_id}", &[right(OperationRead, Instance, ThisMember, &[Instance], &[])]),
        route(Post, "/v1/privileged/lifecycle", &[right(LifecycleManage, Instance, ThisMember, &[Instance], &[])]),
        route(Post, "/v1/privileged/state-exports", &[right(StateExport, Instance, ThisMember, &[Instance], &[])]),
        route(Post, "/v1/privileged/state-imports", &[right(StateImport, Instance, ThisMember, &[Instance], &[])]),
        route(Post, "/v1/privileged/configuration-reloads", &[right(ConfigReload, Instance, ThisMember, &[Instance], &[])]),
        route(Post, "/v1/privileged/session-closures", &[right(SessionClose, BackendCluster, NEW, &[BackendCluster], &[NEW])]),
        route(Get, "/v1/revocation-list", &[right(InstanceRead, Instance, ThisMember, &[Instance], &[])]),
        route(Put, "/v1/revocation-list", &[right(RevocationPublish, RevocationList, Collection, &[RevocationList], &[])]),
    ]
};
